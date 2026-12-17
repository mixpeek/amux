import XCTest

/// Apple Health's own permission sheet, answered as a person does: turn
/// everything on, Allow. Run by ios/test/sim-health.py.
final class HealthAccessUITests: XCTestCase {
    private func shot(_ name: String) {
        let a = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        a.name = name
        a.lifetime = .keepAlways
        add(a)
    }

    func testAllowEverything() throws {
        continueAfterFailure = false
        guard ProcessInfo.processInfo.environment["HEALTH_E2E"] == "1" else { throw XCTSkip("run ios/test/sim-health.py") }
        let app = XCUIApplication()
        // The switch's own key: the app asks iOS as it starts, as it does after
        // the owner turns Apple Health on.
        app.launchArguments += ["-healthSyncEnabled", "YES"]
        app.launch()
        // The sheet is drawn by iOS, inside the app on some versions and by the
        // Health service on others.
        let hosts = [app, XCUIApplication(bundleIdentifier: "com.apple.HealthPrivacyService"), XCUIApplication(bundleIdentifier: "com.apple.springboard")]
        func find(_ label: String) -> XCUIElement? {
            for h in hosts {
                let e = h.descendants(matching: .any).matching(NSPredicate(format: "label == %@", label)).firstMatch
                if e.exists && e.isHittable { return e }
            }
            return nil
        }
        let end = Date().addingTimeInterval(60)
        while find("Turn On All") == nil && Date() < end { sleep(1) }
        if find("Turn On All") == nil { shot("health-no-sheet") }
        let all = try XCTUnwrap(find("Turn On All"), "iOS asks what amux may read")
        shot("h1-health-asks")
        all.tap()
        sleep(1)
        shot("h2-health-all-on")
        let allow = try XCTUnwrap(find("Allow"), "Allow can be pressed")
        allow.tap()
        sleep(3)
        shot("h3-health-allowed")
        XCTAssertNil(find("Turn On All"), "the sheet is answered")
    }
}
