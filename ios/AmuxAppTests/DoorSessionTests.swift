import XCTest

/// The share sheet carries the app's door sign-in (DoorSession). Before it, a
/// share to sandbox.amux.io from X failed on the worker list with
/// `amux returned 401: {"error":"sign in required"}` (2026-12-14).
final class DoorSessionTests: XCTestCase {

    private func cookie(_ name: String, _ domain: String, expires: Date? = nil) -> HTTPCookie {
        var p: [HTTPCookiePropertyKey: Any] = [.name: name, .value: "v-\(name)", .domain: domain, .path: "/"]
        if let expires { p[.expires] = expires }
        return HTTPCookie(properties: p)!
    }

    func testOnlyTheDoorsCookiesForThisHostAreCarried() {
        let now = Date()
        let jar = [
            cookie("amux_door", "sandbox.amux.io"),
            cookie("amux_door_device", ".amux.io"),
            cookie("amux_door_vm", "sandbox.amux.io", expires: now.addingTimeInterval(-60)),
            cookie("amux_door", "other.amux.io"),
            cookie("__Host-amux_owner", "sandbox.amux.io"),
            cookie("amux_door", "evilsandbox.amux.io.example"),
        ]
        let pairs = DoorSession.pairs(from: jar, host: "Sandbox.amux.io", now: now)
        XCTAssertEqual(pairs, ["amux_door": "v-amux_door", "amux_door_device": "v-amux_door_device"])
    }

    func testDomainMatchingIsSuffixOnALabelBoundary() {
        XCTAssertTrue(DoorSession.domainMatches("sandbox.amux.io", host: "sandbox.amux.io"))
        XCTAssertTrue(DoorSession.domainMatches(".amux.io", host: "sandbox.amux.io"))
        XCTAssertFalse(DoorSession.domainMatches("x.amux.io", host: "sandbox.amux.io"))
        XCTAssertFalse(DoorSession.domainMatches("box.amux.io", host: "sandbox.amux.io"))
        XCTAssertFalse(DoorSession.domainMatches("", host: "sandbox.amux.io"))
    }

    /// A share refused by the door is kept, not dropped: opening the app signs
    /// the share sheet in, and the app drains the outbox.
    func testADoorRefusalKeepsTheShareQueuedAndSaysWhatToDo() {
        let err = AmuxClient.ClientError.signIn("sandbox.amux.io")
        XCTAssertTrue(ShareOutbox.isTransient(err))
        let text = err.errorDescription ?? ""
        XCTAssertTrue(text.contains("sign in to sandbox.amux.io"), text)
        XCTAssertFalse(text.contains("401"), text)
    }
}
