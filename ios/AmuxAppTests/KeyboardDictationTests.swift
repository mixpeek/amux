import XCTest

/// The contract between the amux keyboard and the app (Shared/KeyboardDictation.swift).
final class KeyboardDictationTests: XCTestCase {
    func testASessionIsLiveOnlyWhileItsHeartbeatIsFresh() {
        let now = Date(timeIntervalSince1970: 1_000_000)
        XCTAssertTrue(KeyboardDictation.isLive(heartbeat: 999_999, now: now))
        XCTAssertTrue(KeyboardDictation.isLive(heartbeat: 999_997, now: now), "3 s old still counts")
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: 999_990, now: now), "an app that stopped beating is not live")
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: nil, now: now))
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: 0, now: now), "end() writes 0")
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: 1_000_100, now: now), "a heartbeat from the future is not trusted")
    }

    func testTheIdleSettingIsHeldToOneToSixtyMinutes() {
        XCTAssertEqual(KeyboardDictation.idleSeconds(nil), 300)
        XCTAssertEqual(KeyboardDictation.idleSeconds(0), 60)
        XCTAssertEqual(KeyboardDictation.idleSeconds(10), 600)
        XCTAssertEqual(KeyboardDictation.idleSeconds(500), 3600)
    }

    func testAResultIsTypedOnlyForTheTakeThatAskedForIt() {
        let r = KeyboardDictation.Result(take: "t2", text: "  ship it today  ")
        XCTAssertEqual(r.insertion(for: "t2", before: nil), "ship it today")
        XCTAssertNil(r.insertion(for: "t1", before: nil), "a late result from another take is never typed")
        XCTAssertNil(KeyboardDictation.Result(take: "t2", text: "x", error: "transcription failed").insertion(for: "t2", before: nil))
        XCTAssertNil(KeyboardDictation.Result(take: "t2", text: "   ").insertion(for: "t2", before: nil), "silence types nothing")
    }

    func testDictationJoinsTheTextBeforeTheCursorLikeTyping() {
        let r = KeyboardDictation.Result(take: "t", text: "and then")
        XCTAssertEqual(r.insertion(for: "t", before: "We met"), " and then")
        XCTAssertEqual(r.insertion(for: "t", before: "We met "), "and then")
        XCTAssertEqual(r.insertion(for: "t", before: "said \""), "and then")
        XCTAssertEqual(r.insertion(for: "t", before: ""), "and then")
    }

    func testAResultRoundTripsThroughTheAppGroup() {
        let r = KeyboardDictation.Result(take: "abc", text: "hello", error: "")
        XCTAssertEqual(KeyboardDictation.Result(r.dictionary), r)
        XCTAssertNil(KeyboardDictation.Result(["text": "no take"]))
        XCTAssertNil(KeyboardDictation.Result(nil))
    }

    func testATakeNamesItselfAndWhereItCameFrom() {
        let u = KeyboardDictation.dictateURL(server: URL(string: "https://box.example:8824/")!, take: "AB-12_x/..", ms: 1500).absoluteString
        XCTAssertTrue(u.hasPrefix("https://box.example:8824/api/dictate?"), u)
        for want in ["source=ios_keyboard", "clip=AB-12x", "dur_ms=1500", "mime=audio/mp4"] { XCTAssertTrue(u.contains(want), "\(want) in \(u)") }
    }

    func testAWaitingTakeKeepsItsIdAndLengthInItsName() {
        let n = KeyboardDictation.waitingName(take: "6F9C-1", ms: 4200)
        let back = KeyboardDictation.parseWaiting(n)
        XCTAssertEqual(back?.take, "6F9C-1")
        XCTAssertEqual(back?.ms, 4200)
        XCTAssertNil(KeyboardDictation.parseWaiting(".DS_Store"))
    }

    func testOnlyATakeTheServerRefusedIsDropped() {
        XCTAssertTrue(KeyboardDictation.worthKeeping(status: nil), "no connection")
        XCTAssertTrue(KeyboardDictation.worthKeeping(status: 503))
        XCTAssertTrue(KeyboardDictation.worthKeeping(status: 401), "signed out: it goes once you sign in")
        XCTAssertFalse(KeyboardDictation.worthKeeping(status: 422), "the server read it and could not hear anything in it")
        XCTAssertFalse(KeyboardDictation.worthKeeping(status: 413))
    }
}
