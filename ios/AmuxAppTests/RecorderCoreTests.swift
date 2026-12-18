import AVFoundation
import XCTest

/// The native recorder (desktop/amux-recorder-core.swift) on the iOS runtime:
/// the same writers, segments, manifest, gaps and recovery the phone app uses.
/// The source is the synthetic tone (`sources=tone`), so no permission prompt
/// and nothing from the room; the microphone path itself is proven on the Mac
/// (desktop/test/recorder-live-e2e.py) and on a device.
final class RecorderCoreTests: XCTestCase {
    var spool: URL!

    override func setUp() {
        super.setUp()
        spool = FileManager.default.temporaryDirectory.appendingPathComponent("rec-core-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: spool, withIntermediateDirectories: true)
        setenv("AMUX_RECORDER_SPOOL", spool.path, 1)
        setenv("AMUX_RECORDER_SEGMENT_S", "1", 1)
    }

    override func tearDown() {
        let r = NativeRecorder.shared
        if r.isActive { r.stop() }
        try? FileManager.default.removeItem(at: spool)
        super.tearDown()
    }

    private func wait(_ s: Double) { RunLoop.current.run(until: Date().addingTimeInterval(s)) }

    private func manifest(_ id: String) -> RecManifest? {
        NativeRecorder.shared.loadManifest(spool.appendingPathComponent(id))
    }

    func testARecordingIsWrittenAsSegmentsWithAManifest() throws {
        let r = NativeRecorder.shared
        XCTAssertNil(r.start(sources: ["tone"]))
        let id = try XCTUnwrap(r.status()["id"] as? String)
        wait(3.6)
        r.stop()
        let m = try XCTUnwrap(manifest(id))
        XCTAssertEqual(m.state, "stopped")
        XCTAssertGreaterThanOrEqual(m.segments.count, 3, "one second segments, written while recording")
        for s in m.segments {
            let f = try AVAudioFile(forReading: spool.appendingPathComponent(id).appendingPathComponent(s.file))
            XCTAssertGreaterThan(f.length, 0, "\(s.file) decodes")
        }
        XCTAssertEqual(m.gaps.count, 0, "\(m.gaps)")
    }

    /// Audio that arrives late after a call begins does not take the call's
    /// label from the silence that follows it. Fixed times, no real clock.
    func testLateAudioDoesNotTakeTheInterruptionsLabel() throws {
        let fmt = AVAudioFormat(standardFormatWithSampleRate: recorderSampleRate, channels: 1)!
        func gaps(_ deliveries: [(arrived: Int64, source: Double)]) throws -> [RecGap] {
            let w = TrackWriter(track: "mic", dir: spool, startedAt: 0, firstSeq: Int.random(in: 1...90_000))
            var out: [RecGap] = []
            w.onGap = { out.append($0) }
            for (i, d) in deliveries.enumerated() {
                let b = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: AVAudioFrameCount(recorderSampleRate / 10)))
                b.frameLength = b.frameCapacity
                if i == 2 { w.expectGap("interruption") }
                w.append(b, arrivedMs: d.arrived, sourceMs: d.source)
            }
            w.queue.sync {}
            return out
        }
        let late = try gaps([(1000, 0), (1100, 100), (1500, 200), (4700, 3300)])
        XCTAssertEqual(late.map(\.why), ["interruption"], "\(late)")
        XCTAssertGreaterThanOrEqual(late.first?.dur_ms ?? 0, 2900, "\(late)")
        // A source whose clock stopped with the machine still has its gap.
        let slept = try gaps([(1000, 0), (1100, 100), (6200, 200)])
        XCTAssertEqual(slept.map(\.why), ["interruption"], "\(slept)")
        XCTAssertGreaterThanOrEqual(slept.first?.dur_ms ?? 0, 4900, "\(slept)")
    }

    func testAPhoneCallInterruptionIsAGapNotSilence() throws {
        let r = NativeRecorder.shared
        XCTAssertNil(r.start(sources: ["tone"]))
        let id = try XCTUnwrap(r.status()["id"] as? String)
        wait(1.5)
        // The audio session was taken: the handler iOS calls, then no audio.
        r.interrupted(true)
        // Longer than the tone source's 2 s catch-up window (a backlog under it is
        // produced late, not skipped): a 2 s stall sat on that edge, and a slow CI
        // runner measured 1388 ms (red on 12-13, 12-15 and 12-16). 3 s, as the
        // desktop sleep test uses.
        r.sources.compactMap { $0 as? ToneSource }.forEach { $0.stall(3) }
        wait(4.5)
        r.interrupted(false)
        wait(1)
        r.stop()
        let m = try XCTUnwrap(manifest(id))
        XCTAssertTrue(m.gaps.contains { $0.why == "interruption" && $0.dur_ms >= 1500 }, "\(m.gaps)")
    }

    func testARecordingTheSystemKilledIsRecoveredOnTheNextLaunch() throws {
        let r = NativeRecorder.shared
        XCTAssertNil(r.start(sources: ["tone"]))
        let id = try XCTUnwrap(r.status()["id"] as? String)
        wait(2.5)
        // What a killed process leaves: its folder as it was, mid-recording,
        // with an open segment. Copied, because this process must not die.
        let dead = spool.appendingPathComponent(id + "x")
        try FileManager.default.copyItem(at: spool.appendingPathComponent(id), to: dead)
        r.stop()
        var m = try XCTUnwrap(r.loadManifest(dead))
        m.id = id + "x"
        m.state = "recording"
        r.writeManifest(m, dead)
        r.recoverInterrupted()
        let back = try XCTUnwrap(r.loadManifest(dead))
        XCTAssertEqual(back.state, "stopped")
        XCTAssertTrue(back.recovered)
        XCTAssertGreaterThanOrEqual(back.segments.count, 2)
    }
}
