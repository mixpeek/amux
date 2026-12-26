import XCTest
import WebKit
@testable import AmuxApp

final class ScreensModeTests: XCTestCase {
    func testAnIPhoneTurnsOnlyWhileAComputerIsOpen() {
        XCTAssertEqual(ScreensMode.orientations(on: false, phone: true), [.portrait, .portraitUpsideDown])
        XCTAssertEqual(ScreensMode.orientations(on: true, phone: true), .allButUpsideDown)
        XCTAssertEqual(ScreensMode.orientations(on: false, phone: false), .all)
    }

    @MainActor func testTheBackSwipeStepsAsideAndComesBack() {
        let mode = ScreensMode(), page = WKWebView()
        page.allowsBackForwardNavigationGestures = true
        mode.handle(["op": "enter"], from: page)
        XCTAssertTrue(mode.on)
        XCTAssertFalse(page.allowsBackForwardNavigationGestures)
        // Another server's page reloading must not end this one's session.
        mode.pageGone(WKWebView())
        XCTAssertTrue(mode.on)
        mode.pageGone(page)
        XCTAssertFalse(mode.on)
        XCTAssertTrue(page.allowsBackForwardNavigationGestures)
    }
}
