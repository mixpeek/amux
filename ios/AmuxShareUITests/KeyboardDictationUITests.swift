import XCTest

/// The amux keyboard, used as a person uses it (owner, 2026-12-17): turned on in
/// iOS Settings, opened in another app, its mic tapped, amux opened to start
/// listening, back to the app, dictated, and the words are in that app's field.
///
/// Nothing is recorded: the script puts clip.m4a in the app's
/// Documents/simtest, which is what amux hears (KeyboardDictationHost).
/// Run by ios/test/sim-keyboard-dictation.py, which owns the server and the app.
final class KeyboardDictationUITests: XCTestCase {
    private let settings = XCUIApplication(bundleIdentifier: "com.apple.Preferences")
    private let host = XCUIApplication(bundleIdentifier: "com.apple.reminders")
    private let amux = XCUIApplication(bundleIdentifier: "com.EthanSteininger.nextup")

    override func setUpWithError() throws {
        continueAfterFailure = false
        guard ProcessInfo.processInfo.environment["KEYBOARD_E2E"] == "1" else { throw XCTSkip("run ios/test/sim-keyboard-dictation.py") }
    }

    private func shot(_ name: String) {
        let a = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        a.name = name
        a.lifetime = .keepAlways
        add(a)
    }

    private func labelled(_ app: XCUIApplication, _ format: String, _ args: CVarArg...) -> XCUIElement {
        app.descendants(matching: .any).matching(NSPredicate(format: format, argumentArray: args)).firstMatch
    }
    private var mic: XCUIElement { labelled(host, "label == %@", "Dictate with amux") }

    private func tapRow(_ label: String) {
        // Rows only: a page's title can carry the same words as a row on it.
        let rows = settings.descendants(matching: .any).matching(NSPredicate(format: "(elementType == %d OR elementType == %d) AND label BEGINSWITH %@",
            XCUIElement.ElementType.cell.rawValue, XCUIElement.ElementType.button.rawValue, label))
        let row = rows.firstMatch
        _ = row.waitForExistence(timeout: 4)
        for _ in 0..<12 where !(row.exists && row.isHittable) { settings.swipeUp() }
        if !(row.exists && row.isHittable) { shot("settings-missing-" + label) }
        XCTAssertTrue(row.exists && row.isHittable, "Settings shows \(label)")
        row.tap()
    }

    /// Settings > General > Keyboard > Keyboards > Add New Keyboard > amux, then
    /// Allow Full Access: the path the keyboard itself names.
    func test1TurnItOnInSettings() {
        settings.launch()
        tapRow("General")
        tapRow("Keyboard")
        tapRow("Keyboards")
        if !labelled(settings, "label BEGINSWITH %@", "amux").waitForExistence(timeout: 3) {
            tapRow("Add New Keyboard")
            tapRow("amux")
        }
        tapRow("amux")
        let full = settings.switches.matching(NSPredicate(format: "label BEGINSWITH 'Allow Full Access'")).firstMatch
        if !full.waitForExistence(timeout: 10) { shot("settings-no-full-access") }
        XCTAssertTrue(full.exists, "the amux keyboard offers Allow Full Access")
        if (full.value as? String) != "1" {
            let inner = full.switches.firstMatch
            (inner.exists ? inner : full).tap()
            let ok = settings.alerts.buttons["Allow"]
            if ok.waitForExistence(timeout: 5) { ok.tap() }
            sleep(1)
        }
        shot("1-settings-full-access")
        XCTAssertEqual(full.value as? String, "1")
    }

    /// A new reminder's text field with the amux keyboard up. Reminders throws
    /// an empty one away when it goes to the background, so this is needed again
    /// on coming back.
    private func openField() {
        let new = labelled(host, "label BEGINSWITH 'New Reminder' OR identifier == 'New Reminder'")
        if !new.waitForExistence(timeout: 15) { shot("host-app") }
        new.tap()
        // The globe key steps through the keyboards until ours shows.
        for _ in 0..<8 where !mic.waitForExistence(timeout: 3) {
            // iOS's first-run typing tip covers the keys on a new phone.
            let tip = host.buttons["Continue"]
            if tip.exists { tip.tap(); continue }
            let globe = host.buttons["Next keyboard"]
            if globe.exists { globe.tap() }
        }
    }

    func test2DictateIntoAnotherApp() {
        amux.terminate()   // no session left over from an earlier run
        sleep(4)
        host.launch()
        for b in ["Continue", "Not Now", "OK"] {
            let x = host.buttons[b]
            if x.waitForExistence(timeout: 2) { x.tap() }
        }
        openField()
        if !mic.exists { shot("no-amux-keyboard") }
        XCTAssertTrue(mic.exists, "the amux keyboard is up in another app")
        shot("2-keyboard-no-session")

        // First tap: no session, so amux opens, starts listening and says to go back.
        mic.tap()
        XCTAssertTrue(amux.wait(for: .runningForeground, timeout: 20), "the mic opens amux to start listening")
        let banner = labelled(amux, "label CONTAINS 'Keyboard dictation is on'")
        XCTAssertTrue(banner.waitForExistence(timeout: 20), "amux says keyboard dictation is on")
        sleep(1)
        shot("3-amux-says-go-back")

        host.activate()
        if !mic.waitForExistence(timeout: 5) { openField() }
        XCTAssertTrue(mic.exists, "the keyboard is up on coming back")
        let ready = host.staticTexts["Tap to dictate"]
        if !ready.waitForExistence(timeout: 10) { shot("not-ready") }
        XCTAssertTrue(ready.exists, "back in the app, the keyboard is ready")
        let want = ProcessInfo.processInfo.environment["KEYBOARD_WANT"] ?? "pricing"
        // Counted before and after: a reminder an earlier run left behind holds
        // the same words, and once passed this without anything being typed.
        let holding = host.descendants(matching: .any).matching(NSPredicate(format: "value CONTAINS[c] %@", want))
        let before = holding.count
        shot("4-ready")
        mic.tap()
        XCTAssertTrue(labelled(host, "label BEGINSWITH 'Listening'").waitForExistence(timeout: 10), "the keyboard says it is listening")
        shot("5-listening")
        sleep(2)
        mic.tap()

        let end = Date().addingTimeInterval(120)
        while holding.count <= before && Date() < end { sleep(1) }
        shot("6-typed")
        XCTAssertGreaterThan(holding.count, before, "the words are in the other app's field")
        print("KEYBOARD_TYPED=\((holding.element(boundBy: holding.count - 1).value as? String) ?? "")")
    }

    /// The server is down (the script stopped it): nothing is typed, the
    /// keyboard says the take is saved, and the script sees it arrive later.
    func test3ATakeWithNoServerIsKept() {
        host.activate()
        if !mic.waitForExistence(timeout: 5) { openField() }
        if !mic.exists { shot("no-keyboard-offline") }
        XCTAssertTrue(mic.exists)
        if !host.staticTexts["Tap to dictate"].waitForExistence(timeout: 5) {
            mic.tap()
            XCTAssertTrue(amux.wait(for: .runningForeground, timeout: 20))
            sleep(3)
            host.activate()
            if !mic.waitForExistence(timeout: 5) { openField() }
            XCTAssertTrue(host.staticTexts["Tap to dictate"].waitForExistence(timeout: 10))
        }
        mic.tap()
        XCTAssertTrue(labelled(host, "label BEGINSWITH 'Listening'").waitForExistence(timeout: 10))
        sleep(1)
        mic.tap()
        let ok = labelled(host, "label CONTAINS 'This take is saved'").waitForExistence(timeout: 60)
        shot("7-kept")
        XCTAssertTrue(ok, "the keyboard says the take is kept")
    }

    func test4OpeningAmuxSendsWhatWaited() {
        amux.activate()
        XCTAssertTrue(amux.wait(for: .runningForeground, timeout: 20))
        sleep(8)
        shot("8-amux-again")
    }
}
