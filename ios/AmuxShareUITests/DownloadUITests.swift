import XCTest

/// A file downloaded from the dashboard inside the app is saved on the phone,
/// in Files > On My iPhone > amux (owner, 2026-12-05: "iOS downloads should work
/// in iPhone I should be able to download and its on the iPhone documents
/// local"). Before Downloads.swift the web view dropped the tap silently.
///
/// Drives the real app: connect to a server, open a binary file through the
/// app's own link (amux://file), tap the viewer's Download button, and require
/// the page's "Saved to Files" toast. The test runner script then checks the
/// file is in the app's Documents folder.
///
///   TEST_RUNNER_DASHBOARD_URL=https://localhost:8824 TEST_RUNNER_DOWNLOAD_PATH=/abs/file.zip \
///   xcodebuild test -scheme AmuxShareUITests -destination 'platform=iOS Simulator,name=iPhone 17 Pro' \
///     -only-testing:AmuxShareUITests/DownloadUITests
final class DownloadUITests: XCTestCase {
    override func setUp() { continueAfterFailure = false }

    private func shot(_ app: XCUIApplication, _ name: String) {
        let a = XCTAttachment(screenshot: app.screenshot())
        a.name = name
        a.lifetime = .keepAlways
        add(a)
    }

    func testDownloadSavesTheFileToFiles() throws {
        let env = ProcessInfo.processInfo.environment
        guard #available(iOS 16.4, *) else { throw XCTSkip("needs XCUIApplication.open, iOS 16.4+") }
        guard let url = env["DASHBOARD_URL"], !url.isEmpty, let path = env["DOWNLOAD_PATH"], !path.isEmpty else {
            throw XCTSkip("set TEST_RUNNER_DASHBOARD_URL and TEST_RUNNER_DOWNLOAD_PATH to run")
        }
        let app = XCUIApplication()
        app.launch()
        let picker = app.textFields.matching(NSPredicate(format: "placeholderValue == %@", "https://amux.tail-xxxx.ts.net:8824")).firstMatch
        if picker.waitForExistence(timeout: 20) {
            picker.tap(); picker.typeText(url)
            let connect = app.buttons["Connect"]
            for _ in 0..<3 where !app.webViews.firstMatch.waitForExistence(timeout: 10) {
                if connect.exists && connect.isHittable { connect.tap() } else { picker.typeText("\n") }
            }
        }
        if !app.webViews.firstMatch.waitForExistence(timeout: 30) { shot(app, "no-dashboard") }
        XCTAssertTrue(app.webViews.firstMatch.exists, "the dashboard is open")

        var c = URLComponents(string: "amux://file")!
        c.queryItems = [URLQueryItem(name: "server", value: url), URLQueryItem(name: "path", value: path)]
        app.open(c.url!)

        let web = app.webViews.firstMatch
        let download = web.descendants(matching: .any).matching(NSPredicate(format: "label == %@", "Download")).firstMatch
        XCTAssertTrue(download.waitForExistence(timeout: 30), "the file viewer offers Download")
        shot(app, "before-download")
        download.tap()
        let saved = app.descendants(matching: .any).matching(NSPredicate(format: "label CONTAINS %@", "Saved to Files")).firstMatch
        XCTAssertTrue(saved.waitForExistence(timeout: 30), "the page says where the file went")
        shot(app, "after-download")
    }
}
