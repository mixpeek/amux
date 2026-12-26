import Cocoa
import WebKit

// The dashboard's right-click menu as a real macOS menu (owner, 2026-12-25:
// "I want to be able to right click and use the native amux functions for
// everything").
//
// The page knows what is under the pointer, so it picks the items (app.js
// _ctxMenuRoute) and posts them over amuxMenu in place of WebKit's menu. This
// shows them as an NSMenu at the pointer and answers with the index chosen, or
// -1. Where the page offers nothing (a text box, a picture, empty space) it
// posts nothing and WebKit's menu opens as before.
//
// Three items are done here, because a web page cannot: `copy` (text to the
// clipboard), `external` (an http or https address in the default browser,
// even one on this server, which window.open would keep in amux) and `paste`
// (into the focused box, with no permission bubble).
final class PageMenu: NSObject {
    static let shared = PageMenu()

    private final class Entry: NSObject {
        let i: Int, key: String, copy: String, external: String, paste: Bool
        init(_ d: [String: Any]) {
            i = (d["i"] as? NSNumber)?.intValue ?? -1
            key = d["key"] as? String ?? ""
            copy = d["copy"] as? String ?? ""
            external = d["external"] as? String ?? ""
            paste = d["paste"] as? Bool ?? false
        }
    }

    private var token = ""
    private var answered = true
    private weak var webView: WKWebView?
    private var frame: WKFrameInfo?   // the frame that asked is the one answered
    private var menu: NSMenu?

    func show(_ items: [[String: Any]], token: String, in wv: WKWebView, frame: WKFrameInfo) {
        answer(-1)   // a menu still waiting is closed
        self.token = token; answered = false; webView = wv; self.frame = frame
        let m = NSMenu()
        m.autoenablesItems = false
        for d in items.prefix(60) {
            if d["sep"] as? Bool == true { m.addItem(.separator()); continue }
            guard let title = d["title"] as? String, !title.isEmpty else { continue }
            let it = NSMenuItem(title: String(title.prefix(120)), action: #selector(choose(_:)), keyEquivalent: "")
            it.target = self
            it.representedObject = Entry(d)
            m.addItem(it)
        }
        menu = m
        dlog("verdict=page_menu_shown items=\(m.items.map { $0.isSeparatorItem ? "-" : $0.title }.joined(separator: "|"))")
        guard !m.items.isEmpty else { answer(-1); return }
        // A real menu waits for a click, so a test copy chooses through amux://test/page-menu.
        if desktopTestMode { return }
        // Next turn: a menu tracks the mouse until it closes, and WebKit is
        // still delivering the message that asked for it.
        DispatchQueue.main.async { [weak self] in
            guard let self = self, self.token == token, !self.answered else { return }
            guard let w = wv.window, let e = NSEvent.mouseEvent(
                with: .rightMouseDown, location: w.mouseLocationOutsideOfEventStream, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: w.windowNumber, context: nil,
                eventNumber: 0, clickCount: 1, pressure: 1) else { self.answer(-1); return }
            NSMenu.popUpContextMenu(m, with: e, for: wv)
            // The chosen item's action has run by now, or runs in this pass.
            DispatchQueue.main.async { if self.token == token { self.answer(-1) } }
        }
    }

    @objc private func choose(_ sender: NSMenuItem) {
        guard let en = sender.representedObject as? Entry, !answered else { return }
        var done = false
        if !en.copy.isEmpty {
            copyPasteboard.clearContents()
            done = copyPasteboard.setString(en.copy, forType: .string)
        } else if !en.external.isEmpty, let u = URL(string: en.external), u.scheme == "https" || u.scheme == "http" {
            // A test copy opens nothing on the owner's screen.
            done = desktopTestMode || NSWorkspace.shared.open(u)
            dlog("verdict=page_menu_external opened=\(done ? 1 : 0) host=\(u.host ?? "-")")
        } else if en.paste, let wv = webView {
            wv.window?.makeFirstResponder(wv)
            done = NSApp.sendAction(#selector(NSText.paste(_:)), to: wv, from: nil)
        }
        dlog("verdict=page_menu_chosen key=\(en.key) done=\(done ? 1 : 0)")
        answer(en.i, done: done)
    }

    private func answer(_ i: Int, done: Bool = false) {
        guard !answered else { return }
        answered = true
        let t = token.filter { $0.isLetter || $0.isNumber }
        webView?.evaluateJavaScript("typeof window._ctxMenuPicked === 'function' && window._ctxMenuPicked('\(t)', \(i), \(done))", in: frame, in: .page, completionHandler: nil)
    }

    /// amux://test/page-menu?choose=<title>, or no title to close it unchosen.
    func testChoose(_ title: String?) {
        guard desktopTestMode else { return }
        guard let t = title, let m = menu, let i = m.items.firstIndex(where: { $0.title == t }) else {
            dlog("verdict=test_page_menu chosen=none")
            answer(-1)
            return
        }
        m.performActionForItem(at: i)
    }
}
