import XCTest
import UIKit
@testable import AmuxApp

/// The live dashboard has no pull-to-refresh and no outer bounce (owner,
/// 2026-12-22: "scroll down from the top keeps hijacking"); offline, an
/// error or another page keep the pull as the way out.
final class PullRefreshTests: XCTestCase {
    func testTheDashboardStartsWithNoPullAndNoBounce() {
        let sv = UIScrollView()   // a fresh scroll view bounces and has no control
        XCTAssertTrue(sv.bounces)
        XCTAssertTrue(WebView.setPull(sv, refresh: UIRefreshControl(), wanted: false))
        XCTAssertNil(sv.refreshControl)
        XCTAssertFalse(sv.bounces)
        XCTAssertFalse(WebView.setPull(sv, refresh: UIRefreshControl(), wanted: false), "no change the second time")
    }

    func testOfflineGetsThePullBack() {
        let sv = UIScrollView(), refresh = UIRefreshControl()
        WebView.setPull(sv, refresh: refresh, wanted: false)
        XCTAssertTrue(WebView.setPull(sv, refresh: refresh, wanted: true))
        XCTAssertTrue(sv.refreshControl === refresh)
        XCTAssertTrue(sv.bounces)
    }
}
