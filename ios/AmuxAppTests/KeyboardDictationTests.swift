import XCTest

/// The contract between the amux keyboard and the app (Shared/KeyboardDictation.swift).
final class KeyboardDictationTests: XCTestCase {
    func testTheKeyboardSendsOnlyTheContextKindsTheSettingsAllow() {
        let off = KeyboardDictation.contextKinds(fromSettings: ["settings": ["context_kinds": ["app": true]]])
        XCTAssertEqual(off, ["surrounding": false, "selection": false], "off unless the server says on")
        XCTAssertNil(KeyboardDictation.takeContext(take: "t1", before: "Hi", after: "x", selection: "y", kinds: off))
        let on = KeyboardDictation.contextKinds(fromSettings: ["settings": ["context_kinds": ["surrounding": true, "selection": false]]])
        let c = KeyboardDictation.takeContext(take: "t1", before: String(repeating: "b", count: 7000), after: "after", selection: "sel", kinds: on)
        XCTAssertEqual(c?["before"]?.count, 6000, "the end of the text before the cursor")
        XCTAssertEqual(c?["after"], "after")
        XCTAssertNil(c?["selection"], "selection is its own switch")
        let h = KeyboardDictation.contextHeader(c, take: "t1")
        XCTAssertNotNil(h["X-Amux-Dictation-Context"])
        XCTAssertTrue(KeyboardDictation.contextHeader(c, take: "t2").isEmpty, "never another take's context")
        let decoded = try? JSONSerialization.jsonObject(with: Data(base64Encoded: h["X-Amux-Dictation-Context"] ?? "")!) as? [String: String]
        XCTAssertEqual(decoded?["after"], "after")
        XCTAssertNil(decoded?["take"])
    }

    func testASessionIsLiveOnlyWhileItsHeartbeatIsFresh() {
        let now = Date(timeIntervalSince1970: 1_000_000)
        XCTAssertTrue(KeyboardDictation.isLive(heartbeat: 999_999, now: now))
        XCTAssertTrue(KeyboardDictation.isLive(heartbeat: 999_997, now: now), "3 s old still counts")
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: 999_990, now: now), "an app that stopped beating is not live")
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: nil, now: now))
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: 0, now: now), "end() writes 0")
        XCTAssertFalse(KeyboardDictation.isLive(heartbeat: 1_000_100, now: now), "a heartbeat from the future is not trusted")
    }

    func testLoudnessMapsAQuietRoomToZeroAndCloseSpeechToOne() {
        XCTAssertEqual(KeyboardDictation.level(rms: 0), 0, "silence")
        XCTAssertEqual(KeyboardDictation.level(rms: 0.0017), 0, accuracy: 0.01, "-55 dBFS is the floor")
        XCTAssertEqual(KeyboardDictation.level(rms: 0.316), 1, accuracy: 0.01, "-10 dBFS is full scale")
        XCTAssertEqual(KeyboardDictation.level(rms: 1), 1, "louder is held to 1")
        let mid = KeyboardDictation.level(rms: 0.03)  // about -30 dBFS, ordinary speech
        XCTAssertGreaterThan(mid, 0.4); XCTAssertLessThan(mid, 0.7)
        let samples: [Float] = [0.5, -0.5, 0.5, -0.5]
        samples.withUnsafeBufferPointer { XCTAssertEqual(KeyboardDictation.rms($0), 0.5, accuracy: 1e-6) }
        [Float]().withUnsafeBufferPointer { XCTAssertEqual(KeyboardDictation.rms($0), 0) }
    }

    func testAStaleLevelReadsAsSilenceSoTheBarsDoNotFreeze() {
        let now = Date(timeIntervalSince1970: 1_000_000)
        XCTAssertEqual(KeyboardDictation.freshLevel([0.6, 999_999.8], now: now), 0.6)
        XCTAssertNil(KeyboardDictation.freshLevel([0.6, 999_999.0], now: now), "a second old: amux stopped publishing")
        XCTAssertNil(KeyboardDictation.freshLevel(nil, now: now))
        XCTAssertNil(KeyboardDictation.freshLevel([0.6], now: now))
        XCTAssertEqual(KeyboardDictation.freshLevel([4.0, 1_000_000], now: now), 1, "held to 0...1")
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
