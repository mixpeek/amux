// Dictation on a Mac without the on-device recognizer (desktop/amux-dictation-relay.swift).
//   xcrun swiftc -parse-as-library -target arm64-apple-macos12.0 -o /tmp/relay desktop/amux-dictation-core.swift desktop/amux-dictation-relay.swift desktop/amux-dictbar-core.swift desktop/amux-recorder-core.swift desktop/amux-webcookies.swift desktop/test/dictation-relay-test.swift && AMUX_DICTATION_TAKES=$(mktemp -d) /tmp/relay
import AVFoundation
import Foundation

@main struct T {
    static func buffer(_ amp: Float, rate: Double = 44_100, channels: AVAudioChannelCount = 2) -> AVAudioPCMBuffer {
        let f = AVAudioFormat(standardFormatWithSampleRate: rate, channels: channels)!
        let b = AVAudioPCMBuffer(pcmFormat: f, frameCapacity: 4410)!
        b.frameLength = 4410
        for c in 0..<Int(channels) { for i in 0..<4410 { b.floatChannelData![c][i] = amp * sinf(Float(i) * 0.06) } }
        return b
    }
    static func main() async {
        var bad = 0
        func check(_ what: String, _ ok: Bool, _ got: Any = "") { print((ok ? "ok   " : "FAIL ") + what + (ok ? "" : ": \(got)")); bad += ok ? 0 : 1 }

        let said = RelayTake()
        for _ in 0..<20 { said.ingest(buffer(0.2)) }
        check("speech is not silence", !said.silent, said.loudestDb)
        let r = try? await said.finish()
        check("the take comes back as audio with no words", r?.text == "" && (r?.audio?.count ?? 0) > 2000, r?.audio?.count ?? 0)
        let out = FileManager.default.temporaryDirectory.appendingPathComponent("relay-\(UUID().uuidString).m4a")
        try? r?.audio?.write(to: out)
        let f = try? AVAudioFile(forReading: out)
        let secs = f.map { Double($0.length) / $0.fileFormat.sampleRate } ?? 0
        check("and that audio is a whole 2 s file", abs(secs - 2) < 0.25, secs)
        try? FileManager.default.removeItem(at: out)

        let quiet = RelayTake()
        for _ in 0..<20 { quiet.ingest(buffer(0.0005)) }
        check("a silent microphone is silence, never sent to a speech model", quiet.silent, quiet.loudestDb)
        quiet.cancel()

        let none = RelayTake()
        check("no sound at all is silence", none.silent)
        do { _ = try await none.finish(); check("and says the microphone gave nothing", false) } catch { check("and says the microphone gave nothing", true) }

        check("words go in where they were spoken", dictMayPasteLate(spokenTo: 7, inFront: 7, takeRunning: false))
        check("never into another app you moved to", !dictMayPasteLate(spokenTo: 7, inFront: 8, takeRunning: false))
        check("never while you speak again", !dictMayPasteLate(spokenTo: 7, inFront: 7, takeRunning: true))
        check("never when nobody was in front", !dictMayPasteLate(spokenTo: nil, inFront: nil, takeRunning: false))
        try? await Task.sleep(nanoseconds: 200_000_000)
        let left = (try? FileManager.default.contentsOfDirectory(atPath: DictationTakeFiles.dir.path)) ?? []
        check("no recording is left behind", left.isEmpty, left)
        print(bad == 0 ? "PASS" : "\(bad) failed"); exit(bad == 0 ? 0 : 1)
    }
}
