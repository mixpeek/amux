import XCTest

/// Settings > Permissions and the first launch (PermissionRules.swift).
final class PermissionRulesTests: XCTestCase {
    func testTheFirstLaunchAsksOnlyWhatWasNeverAnswered() {
        var s = Dictionary(uniqueKeysWithValues: PermissionKind.allCases.map { ($0, PermissionState.notAsked) })
        XCTAssertEqual(PermissionRules.toAsk(s, asked: []), PermissionKind.allCases)
        s[.location] = .granted; s[.camera] = .denied; s[.motion] = .unavailable; s[.health] = .unknown
        XCTAssertEqual(PermissionRules.toAsk(s, asked: []), [.microphone, .photos, .bluetooth, .notifications])
        // Asked once already: a question the person swiped away does not come back.
        XCTAssertEqual(PermissionRules.toAsk(s, asked: ["microphone", "photos", "bluetooth"]), [.notifications])
    }

    func testASwitchIsOnOnlyWhenIosAndTheOwnerBothSaySo() {
        XCTAssertTrue(PermissionRules.isOn(.granted, allowed: true))
        XCTAssertFalse(PermissionRules.isOn(.granted, allowed: false))
        for s in [PermissionState.denied, .notAsked, .unknown, .unavailable] { XCTAssertFalse(PermissionRules.isOn(s, allowed: true)) }
    }

    func testTurningOnAsksOnceThenOpensSettings() {
        XCTAssertEqual(PermissionRules.turnOn(.notAsked), .ask)
        XCTAssertEqual(PermissionRules.turnOn(.denied), .openSettings)
        XCTAssertEqual(PermissionRules.turnOn(.granted), .nothing)
    }

    func testTheOwnersOffIsKeptPerPermission() {
        let d = UserDefaults(suiteName: "permission-rules-tests")!
        defer { d.removePersistentDomain(forName: "permission-rules-tests") }
        XCTAssertTrue(PermissionKind.camera.allowed(in: d))
        d.set(true, forKey: PermissionKind.camera.offKey)
        XCTAssertFalse(PermissionKind.camera.allowed(in: d))
        XCTAssertTrue(PermissionKind.microphone.allowed(in: d))
    }
}
