import AVFoundation
import Foundation

// Dictation into any app on every Mac (owner, 2026-12-23: "I also still don't
// see our dictation experience on Mac mirroring what Athena does").
//
// Apple's on-device recognizer needs macOS 26. Below it the bar never appeared,
// fn did nothing outside amux, and the only trace was a log line
// (global_dictation_off why=needs_macos_26): 8 takes in one evening on the
// owner's older Mac. Athena works there because it sends the sound to a server.
// So does this: RelayTake records the take, and the amux server's own engine
// (POST /api/dictate, the one dictation in the page uses) hears it.
//
// The same take stands in on macOS 26 while the speech model is missing or
// still downloading.

/// One take, whoever recognizes it.
protocol DictTake: AnyObject {
    var onLevel: ((Double) -> Void)? { get set }
    func ingest(_ buf: AVAudioPCMBuffer)
    func finish() async throws -> DictationResult
    func cancel()
}

@available(macOS 26.0, *)
extension DictationTake: DictTake {}

/// Sound quieter than this for the whole take is a take nobody spoke in. A
/// speech model given silence writes something anyway ("Thank you.",
/// "Altyazı M.K."), and that was pasted; so silence is never sent to one.
let dictSilenceDb: Double = -52

final class RelayTake: DictTake {
    var onLevel: ((Double) -> Void)?
    private let queue = DispatchQueue(label: "amux.dictation.relay")
    private let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 16_000, channels: 1, interleaved: false)!
    private var converter: AVAudioConverter?
    private var file: AVAudioFile?
    private let fileURL = DictationTakeFiles.newURL()
    private var lastLevelAt: TimeInterval = 0
    private var loudest: Double = -160
    let startedAt = Date()

    /// The loudest tenth of a second or so, in dBFS.
    var loudestDb: Double { queue.sync { loudest } }
    var silent: Bool { loudestDb < dictSilenceDb }

    func ingest(_ buf: AVAudioPCMBuffer) {
        queue.async { [self] in
            if converter == nil || converter?.inputFormat != buf.format { converter = AVAudioConverter(from: buf.format, to: format) }
            guard let conv = converter,
                  let out = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(Double(buf.frameLength) * format.sampleRate / buf.format.sampleRate) + 64)
            else { return }
            var given = false, err: NSError?
            conv.convert(to: out, error: &err) { _, status in
                if given { status.pointee = .noDataNow; return nil }
                given = true; status.pointee = .haveData
                return buf
            }
            guard err == nil, out.frameLength > 0, let ch = out.floatChannelData?[0] else { return }
            var sum: Float = 0
            for i in 0..<Int(out.frameLength) { sum += ch[i] * ch[i] }
            let db = 20 * log10(max(Double(sqrt(sum / Float(out.frameLength))), 1e-8))
            loudest = max(loudest, db)
            if file == nil {
                file = try? AVAudioFile(forWriting: fileURL, settings: [AVFormatIDKey: kAudioFormatMPEG4AAC, AVSampleRateKey: format.sampleRate,
                                                                        AVNumberOfChannelsKey: 1, AVEncoderBitRateKey: 32000],
                                        commonFormat: format.commonFormat, interleaved: format.isInterleaved)
            }
            try? file?.write(from: out)
            let now = ProcessInfo.processInfo.systemUptime
            guard now - lastLevelAt > 0.066 else { return }
            lastLevelAt = now
            let v = max(0, min(1, (db + 50) / 40))
            DispatchQueue.main.async { [weak self] in self?.onLevel?(v) }
        }
    }

    /// The recording, with no words: the server hears it.
    func finish() async throws -> DictationResult {
        let ms = Int(Date().timeIntervalSince(startedAt) * 1000)
        queue.sync { file = nil }
        let audio = try? Data(contentsOf: fileURL)
        try? FileManager.default.removeItem(at: fileURL)
        guard let a = audio, !a.isEmpty else { throw DictationError.unavailable("the microphone gave no sound") }
        return DictationResult(text: "", audio: a, ms: ms, finishMs: 0)
    }

    func cancel() { queue.async { [self] in file = nil; try? FileManager.default.removeItem(at: fileURL) } }
}

/// Where words that took a moment to come back may go: pasted only when the
/// person is still in the app they spoke to and is not speaking again.
func dictMayPasteLate(spokenTo: Int32?, inFront: Int32?, takeRunning: Bool) -> Bool {
    !takeRunning && spokenTo != nil && spokenTo == inFront
}
