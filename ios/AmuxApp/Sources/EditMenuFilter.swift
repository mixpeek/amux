import UIKit

/// What the dashboard's text menu on iOS may carry (AmuxWebView.buildMenu).
///
/// WebKit adds "Copy Link with Highlight" (a text-fragment link) to every
/// selection's menu, in a menu of its own beside the standard edit items, so
/// removing the standard identifiers left it behind as the only item. The
/// owner, 2026-12-23, selecting an approved message in a worker's Outbound tab
/// on his iPhone: "this copy with highlights thing is wrong". A dashboard link
/// with a highlight opens nothing useful, and amux's own selection menu (Look
/// up, Copy, Read aloud, Pin) is the one for page text. Native Copy stays
/// wherever the system menu is kept (a text box being edited).
enum EditMenuFilter {
    /// A text-fragment ("with Highlight") item or the menu that holds it. The
    /// identifier is WebKit's and not public, so a localized English title is
    /// the fallback.
    static func isLinkWithHighlight(identifier: String, title: String) -> Bool {
        let id = identifier.lowercased()
        if id.contains("textfragment") || id.contains("text-fragment") || id.contains("highlight") { return true }
        return title.range(of: "with highlight", options: .caseInsensitive) != nil
    }

    static func isLinkWithHighlight(_ e: UIMenuElement) -> Bool {
        if let m = e as? UIMenu { return isLinkWithHighlight(identifier: m.identifier.rawValue, title: m.title) }
        if let a = e as? UIAction { return isLinkWithHighlight(identifier: a.identifier.rawValue, title: a.title) }
        if let c = e as? UICommand { return isLinkWithHighlight(identifier: NSStringFromSelector(c.action), title: c.title) }
        return isLinkWithHighlight(identifier: "", title: e.title)
    }

    /// `children` without any "with Highlight" item, nested menus included.
    /// A menu left empty by the removal goes too.
    static func dropLinkWithHighlight(_ children: [UIMenuElement]) -> [UIMenuElement] {
        children.compactMap { e in
            if isLinkWithHighlight(e) { return nil }
            guard let m = e as? UIMenu else { return e }
            let kept = dropLinkWithHighlight(m.children)
            if kept.count == m.children.count { return m }
            return kept.isEmpty ? nil : m.replacingChildren(kept)
        }
    }
}
