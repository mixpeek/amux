import XCTest
import SwiftUI
@testable import AmuxApp

/// The status bar's text color follows the page (owner screenshot,
/// 2026-12-22: a light page under a white clock read as empty space).
final class PageAppearanceTests: XCTestCase {
    func testALightPageGetsDarkStatusBarText() {
        // The dashboard's light --bg, #fafafa.
        let light = UIColor(red: 0xfa / 255.0, green: 0xfa / 255.0, blue: 0xfa / 255.0, alpha: 1)
        XCTAssertEqual(PageAppearance.scheme(for: light), .light)
        XCTAssertEqual(PageAppearance.scheme(for: .white), .light)
    }

    func testADarkPageKeepsLightStatusBarText() {
        // The app's dark background, #2A2D32.
        let dark = UIColor(red: 0.165, green: 0.176, blue: 0.196, alpha: 1)
        XCTAssertEqual(PageAppearance.scheme(for: dark), .dark)
        XCTAssertEqual(PageAppearance.scheme(for: .black), .dark)
    }

    func testNoThemeColorKeepsDark() {
        XCTAssertEqual(PageAppearance.scheme(for: nil), .dark)
    }
}
