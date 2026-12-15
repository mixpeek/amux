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
}
