import XCTest

/// Screen recording on iOS (owner, 2026-12-10). Drives the shipping queue,
/// upload URL builder and audio mixer against a temp directory; no ReplayKit,
/// no server, no App Group.
final class ScreenRecordingTests: XCTestCase {
    private var dir: URL!

    override func setUp() {
        dir = ScreenRecordingQueue.directory(
            root: FileManager.default.temporaryDirectory.appendingPathComponent("screenrec-\(UUID().uuidString)"))
    }
    override func tearDown() { try? FileManager.default.removeItem(at: dir.deletingLastPathComponent()) }

    private func rec(_ id: String, started: Int64 = 1_000) -> PendingRecording {
        PendingRecording(id: id, startedAtMs: started, durMs: 5_000, tzOffsetMin: -300, device: "iPhone")
    }

    private func movie(_ id: String, bytes: Int = 32) throws {
        try Data(repeating: 1, count: bytes).write(to: ScreenRecordingQueue.movieURL(id, in: dir))
    }

    // MARK: ids and URL

    func testNewIDIsValidForTheServer() {
        let id = ScreenRecordingQueue.newID(now: Date(timeIntervalSince1970: 1_797_000_000))
        XCTAssertTrue(ScreenRecordingQueue.isValidID(id), id)
        XCTAssertTrue(id.hasPrefix("ios-2026"), id)
    }

    func testIDValidation() {
        XCTAssertFalse(ScreenRecordingQueue.isValidID("abc"))
        XCTAssertFalse(ScreenRecordingQueue.isValidID(String(repeating: "a", count: 65)))
        XCTAssertFalse(ScreenRecordingQueue.isValidID("abc/def"))
        XCTAssertFalse(ScreenRecordingQueue.isValidID("abc def"))
        XCTAssertTrue(ScreenRecordingQueue.isValidID("abc_DEF-123"))
    }

    func testUploadURLCarriesEveryFieldAndEscapesPlus() throws {
        var r = rec("ios-20261210-120000-abcdef", started: 1_797_000_000_123)
        r.device = "The owner's iPhone 16+ & co"
        let url = try XCTUnwrap(ScreenRecordingQueue.uploadURL(server: URL(string: "https://host:8824")!, recording: r))
        XCTAssertEqual(url.path, "/api/recordings/upload")
        XCTAssertFalse(url.query!.contains("+"), url.query!)
        let items = URLComponents(url: url, resolvingAgainstBaseURL: false)!.queryItems!
        let q = Dictionary(uniqueKeysWithValues: items.map { ($0.name, $0.value ?? "") })
        XCTAssertEqual(q["id"], r.id)
        XCTAssertEqual(q["started_at"], "1797000000123")
        XCTAssertEqual(q["dur_ms"], "5000")
        XCTAssertEqual(q["tz_offset_min"], "-300")
        XCTAssertEqual(q["mime"], "video/mp4")
        XCTAssertEqual(q["device"], "The owner's iPhone 16+ & co")
        XCTAssertEqual(q["source"], "ios")
    }

    func testTzOffsetIsMinutesEastOfUTC() {
        let d = Date(timeIntervalSince1970: 1_797_000_000)
        XCTAssertEqual(ScreenRecordingQueue.tzOffsetMinutes(at: d, zone: TimeZone(secondsFromGMT: 5 * 3600 + 1800)!), 330)
        XCTAssertEqual(ScreenRecordingQueue.tzOffsetMinutes(at: d, zone: TimeZone(secondsFromGMT: -8 * 3600)!), -480)
    }

    // MARK: queue

    func testPendingIsOldestFirstAndSkipsRecordsWithoutAMovie() throws {
        try movie("bbbbbb"); try ScreenRecordingQueue.enqueue(rec("bbbbbb", started: 2_000), in: dir)
        try movie("aaaaaa"); try ScreenRecordingQueue.enqueue(rec("aaaaaa", started: 1_000), in: dir)
        try ScreenRecordingQueue.enqueue(rec("gone00"), in: dir)   // movie never written
        XCTAssertEqual(ScreenRecordingQueue.pending(in: dir).map(\.id), ["aaaaaa", "bbbbbb"])
    }

    func testAMovieStillBeingWrittenIsNotPending() throws {
        try movie("live00")
        XCTAssertTrue(ScreenRecordingQueue.pending(in: dir).isEmpty)
    }

    func testDrainDeletesOnlyAfterSuccess() async throws {
        try movie("okokok"); try ScreenRecordingQueue.enqueue(rec("okokok", started: 1), in: dir)
        try movie("failed"); try ScreenRecordingQueue.enqueue(rec("failed", started: 2), in: dir)
        var seen: [String] = []
        let result = await ScreenRecordingQueue.drain(in: dir) { r, file in
            XCTAssertTrue(FileManager.default.fileExists(atPath: file.path))
            seen.append(r.id)
            if r.id == "failed" { throw URLError(.notConnectedToInternet) }
        }
        XCTAssertEqual(seen, ["okokok", "failed"])
        XCTAssertEqual(result.uploaded, ["okokok"])
        XCTAssertEqual(result.failed, ["failed"])
        XCTAssertNotNil(result.lastError)
        XCTAssertFalse(FileManager.default.fileExists(atPath: ScreenRecordingQueue.movieURL("okokok", in: dir).path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: ScreenRecordingQueue.movieURL("failed", in: dir).path))
        let left = ScreenRecordingQueue.pending(in: dir)
        XCTAssertEqual(left.map(\.id), ["failed"])
        XCTAssertEqual(left.first?.attempts, 1)
        XCTAssertNotNil(left.first?.lastError)
    }

    func testMarkFailedAfterTheOtherProcessFinishedIsANoOp() throws {
        try movie("racer0"); try ScreenRecordingQueue.enqueue(rec("racer0"), in: dir)
        ScreenRecordingQueue.complete(id: "racer0", in: dir)
        ScreenRecordingQueue.markFailed(id: "racer0", error: "late", in: dir)
        XCTAssertTrue(ScreenRecordingQueue.pending(in: dir).isEmpty)
        XCTAssertTrue((try FileManager.default.contentsOfDirectory(atPath: dir.path)).isEmpty)
    }

    // MARK: active recording

    func testRecordingStateFollowsTheHeartbeat() {
        let a = ActiveRecording(id: "active", startedAtMs: 0, tzOffsetMin: 0, device: "iPhone", heartbeatMs: 100_000)
        ScreenRecordingQueue.writeActive(a, in: dir)
        XCTAssertTrue(ScreenRecordingQueue.isRecording(in: dir, nowMs: 110_000))
        XCTAssertFalse(ScreenRecordingQueue.isRecording(in: dir, nowMs: 200_000))
        ScreenRecordingQueue.clearActive(in: dir)
        XCTAssertFalse(ScreenRecordingQueue.isRecording(in: dir, nowMs: 100_000))
    }

    func testAKilledRecordingIsQueuedWithWhatReachedDisk() throws {
        let a = ActiveRecording(id: "killed", startedAtMs: 10_000, tzOffsetMin: 60, device: "iPad", heartbeatMs: 70_000)
        ScreenRecordingQueue.writeActive(a, in: dir)
        try movie("killed", bytes: 100)
        XCTAssertNil(ScreenRecordingQueue.recoverStale(in: dir, nowMs: 80_000), "fresh heartbeat: still recording")
        let r = try XCTUnwrap(ScreenRecordingQueue.recoverStale(in: dir, nowMs: 200_000))
        XCTAssertEqual(r.durMs, 60_000)
        XCTAssertEqual(r.tzOffsetMin, 60)
        XCTAssertNotNil(r.lastError)
        XCTAssertNil(ScreenRecordingQueue.readActive(in: dir))
        XCTAssertEqual(ScreenRecordingQueue.pending(in: dir).map(\.id), ["killed"])
    }

    func testAKilledRecordingWithNoBytesIsDropped() throws {
        let a = ActiveRecording(id: "empty0", startedAtMs: 0, tzOffsetMin: 0, device: "iPhone", heartbeatMs: 0)
        ScreenRecordingQueue.writeActive(a, in: dir)
        try movie("empty0", bytes: 0)
        XCTAssertNil(ScreenRecordingQueue.recoverStale(in: dir, nowMs: 999_999))
        XCTAssertTrue((try FileManager.default.contentsOfDirectory(atPath: dir.path)).isEmpty)
    }

    // MARK: audio mixing

    func testTwoSourcesSumOnTheSharedTimeline() throws {
        var t = AudioTimeline(rate: 10, origin: 100)
        t.add([0.1, 0.1, 0.1, 0.1], at: 100.0)       // app audio, frames 0..3
        t.add([0.2, 0.2], at: 100.2)                  // mic, frames 2..3
        let out = try XCTUnwrap(t.drain(upTo: 100.6))
        XCTAssertEqual(out.startFrame, 0)
        XCTAssertEqual(out.samples.count, 6)
        let expected: [Float] = [0.1, 0.1, 0.3, 0.3, 0, 0]
        for (a, b) in zip(out.samples, expected) { XCTAssertEqual(a, b, accuracy: 1e-6) }
        XCTAssertNil(t.drain(upTo: 100.6), "nothing new")
    }

    func testMixIsClippedAndLateSamplesAreDropped() throws {
        var t = AudioTimeline(rate: 10, origin: 0)
        t.add([0.8, 0.8], at: 0)
        t.add([0.8, 0.8], at: 0)
        let first = try XCTUnwrap(t.drain(upTo: 0.2))
        XCTAssertEqual(first.samples, [1, 1])
        t.add([0.5, 0.5, 0.5], at: 0.1)   // frame 1 already emitted, frames 2..3 land
        XCTAssertEqual(t.lateFrames, 1)
        let second = try XCTUnwrap(t.drainAll())
        XCTAssertEqual(second.startFrame, 2)
        XCTAssertEqual(second.samples, [0.5, 0.5])
    }

    func testAClockJumpDoesNotAllocateMinutesOfSilence() {
        var t = AudioTimeline(rate: 48_000, origin: 0)
        t.add([0.1], at: 0)
        t.add([0.2], at: 3_600)          // an hour ahead
        XCTAssertEqual(t.pending.count, 2)
    }
}
