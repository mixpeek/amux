import UIKit
import XCTest

/// The dashboard's text menu drops WebKit's "Copy Link with Highlight" and keeps
/// native Copy (EditMenuFilter.swift; owner, 2026-12-23).
final class EditMenuFilterTests: XCTestCase {
    func testTheHighlightLinkGoesAndCopyStays() {
        let copy = UIAction(title: "Copy", identifier: UIAction.Identifier("com.apple.menu.copy")) { _ in }
        let highlight = UIMenu(title: "", identifier: UIMenu.Identifier("WKTextFragmentMenu"), options: .displayInline,
                               children: [UIAction(title: "Copy Link with Highlight") { _ in }])
        let kept = EditMenuFilter.dropLinkWithHighlight([copy, highlight])
        XCTAssertEqual(kept.map(\.title), ["Copy"])
    }

    func testAnItemNamedOnlyByItsTitleGoesFromANestedMenu() {
        let paste = UIAction(title: "Paste") { _ in }
        let edit = UIMenu(title: "", identifier: UIMenu.Identifier("com.apple.menu.standard-edit"),
                          children: [paste, UIAction(title: "Copy Link with Highlight") { _ in }])
        let kept = EditMenuFilter.dropLinkWithHighlight([edit])
        XCTAssertEqual(kept.count, 1)
        XCTAssertEqual((kept.first as? UIMenu)?.children.map(\.title), ["Paste"])
    }

    func testAMenuLeftEmptyGoesAndOrdinaryItemsAreUntouched() {
        let only = UIMenu(title: "", children: [UIAction(title: "Copy Link with Highlight") { _ in }])
        XCTAssertTrue(EditMenuFilter.dropLinkWithHighlight([only]).isEmpty)
        XCTAssertFalse(EditMenuFilter.isLinkWithHighlight(identifier: "com.apple.menu.lookup", title: "Look Up"))
        XCTAssertFalse(EditMenuFilter.isLinkWithHighlight(identifier: "", title: "Copy"))
    }
}
