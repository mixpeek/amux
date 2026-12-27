import XCTest

/// The first launch asks for every permission, and Settings > Permissions
/// switches each one (owner, 2026-12-26). Answers iOS's own questions in the
/// simulator, which has no Bluetooth radio and no motion coprocessor, so those
/// two rows are not on this screen.
///
///     -only-testing:AmuxShareUITests/PermissionSetupUITests   (a fresh install: uninstall the app first)
final class PermissionSetupUITests: XCTestCase {
    override func setUp() { continueAfterFailure = false }

    private let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")

    private func shot(_ name: String) {
        let a = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        a.name = name
        a.lifetime = .keepAlways
        add(a)
    }

    func testTheFirstLaunchAsksForEverythingUnderTheNameAmux() throws {
        let app = XCUIApplication()
        app.launchEnvironment["AMUX_PERMISSION_SETUP"] = "1"
        app.launch()
        let button = app.buttons["permission-setup-button"]
        XCTAssertTrue(button.waitForExistence(timeout: 60), "the first launch shows the permission screen")
        shot("1-setup")
        button.tap()

        // Apple Health asks on a sheet of its own, drawn in the app or by its service (HealthAccessUITests).
        let hosts = [app, XCUIApplication(bundleIdentifier: "com.apple.HealthPrivacyService"), springboard]
        func health(_ label: String) -> XCUIElement? {
            for h in hosts {
                let e = h.descendants(matching: .any).matching(NSPredicate(format: "label == %@", label)).firstMatch
                if e.exists && e.isHittable { return e }
            }
            return nil
        }
        var asked: [String] = [], healthAsked = false
        let end = Date().addingTimeInterval(240)
        while Date() < end, button.label != "Done" {
            let alert = springboard.alerts.firstMatch
            if alert.exists {
                let label = alert.label
                if asked.last != label { asked.append(label); shot("ask-\(asked.count)") }
                for b in ["Allow While Using App", "Allow", "OK"] where alert.buttons[b].exists { alert.buttons[b].tap(); break }
                continue
            }
            if asked.count >= 5, let all = health("Turn On All") {
                if !healthAsked { healthAsked = true; shot("ask-health") }
                all.tap()
                sleep(1)
                health("Allow")?.tap()
                sleep(2)
            }
            Thread.sleep(forTimeInterval: 0.5)
        }
        if button.label != "Done" { shot("stuck") }
        XCTAssertEqual(button.label, "Done", "every question was asked; saw \(asked)")
        for word in ["location", "Microphone", "Camera", "Photo", "Notifications"] {
            XCTAssertTrue(asked.contains { $0.localizedCaseInsensitiveContains(word) }, "\(word) was asked for; saw \(asked)")
        }
        XCTAssertTrue(healthAsked, "Apple Health was asked for")
        XCTAssertTrue(asked.allSatisfy { $0.contains("Amux") }, "each question names Amux; saw \(asked)")
        shot("2-answered")

        for k in ["location", "microphone", "camera", "photos", "notifications", "health"] {
            let row = app.switches["permission-" + k]
            XCTAssertTrue(row.waitForExistence(timeout: 10), "\(k) has a switch")
            XCTAssertEqual(row.value as? String, "1", "\(k) was allowed, so it shows on")
        }
        let mic = app.switches["permission-microphone"]
        XCTAssertTrue(mic.waitForExistence(timeout: 10))
        XCTAssertEqual(mic.value as? String, "1", "an allowed permission shows on")
        mic.switches.firstMatch.tap()
        XCTAssertTrue(mic.wait(for: \.value, is: "0"), "and turns off")
        mic.switches.firstMatch.tap()
        XCTAssertTrue(mic.wait(for: \.value, is: "1"), "and on again")

        button.tap()
        app.terminate()
        app.launch()
        XCTAssertFalse(button.waitForExistence(timeout: 8), "the second launch asks for nothing")
        XCUIDevice.shared.press(.home)
        XCTAssertTrue(springboard.icons["Amux"].waitForExistence(timeout: 10), "the Home Screen icon reads Amux")
        shot("3-home")
    }
}

private extension XCUIElement {
    func wait(for path: KeyPath<XCUIElement, Any?>, is want: String, timeout: TimeInterval = 8) -> Bool {
        let end = Date().addingTimeInterval(timeout)
        while Date() < end { if self[keyPath: path] as? String == want { return true }; Thread.sleep(forTimeInterval: 0.2) }
        return self[keyPath: path] as? String == want
    }
}
