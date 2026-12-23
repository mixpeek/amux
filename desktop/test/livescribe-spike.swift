// Step 0 for the live transcript (MSG-160399): how soon does Apple's on-device
// recognizer say what it heard, and can it hear both sides of a call at once?
// Feeds sound files to one SpeechAnalyzer each, at the speed a microphone would
// (4096 frames at 48 kHz), and prints every result as a JSON line. The numbers
// are worked out by livescribe-latency.py, which also builds and runs this.
//
//   livescribe-spike [--options volatile,fast] [--pause-ms 0] name=file.wav ...
//
// --pause-ms N asks for final words after N ms of quiet. 0 leaves the
// recognizer to decide by itself. --flat-out feeds as fast as it can (word times, not latency).
import AVFoundation
import Foundation
import Speech

let out = FileHandle.standardOutput
let outLock = NSLock()
func emit(_ o: [String: Any]) {
    guard var d = try? JSONSerialization.data(withJSONObject: o, options: [.sortedKeys]) else { return }
    d.append(10)
    outLock.lock(); out.write(d); outLock.unlock()
}
nonisolated(unsafe) var flatOut = false
func die(_ s: String) -> Never { FileHandle.standardError.write((s + "\n").data(using: .utf8)!); exit(1) }

@available(macOS 26.0, *)
final class Lane: @unchecked Sendable {
    let name: String, file: AVAudioFile, transcriber: SpeechTranscriber, analyzer: SpeechAnalyzer, format: AVAudioFormat
    let feed: AsyncStream<AnalyzerInput>.Continuation
    let stream: AsyncStream<AnalyzerInput>
    init(_ name: String, _ path: String, _ loc: Locale, _ opts: Set<SpeechTranscriber.ReportingOption>) async throws {
        self.name = name
        file = try AVAudioFile(forReading: URL(fileURLWithPath: path))
        transcriber = SpeechTranscriber(locale: loc, transcriptionOptions: [], reportingOptions: opts, attributeOptions: [.audioTimeRange, .transcriptionConfidence])
        guard let f = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [transcriber]) else { die("no audio format for the speech model") }
        format = f
        analyzer = SpeechAnalyzer(modules: [transcriber])
        (stream, feed) = AsyncStream<AnalyzerInput>.makeStream()
        try await analyzer.prepareToAnalyze(in: f)
        try await analyzer.start(inputSequence: stream)
    }
    func listen(_ t0: Date) -> Task<Void, Never> {
        Task {
            do {
                for try await r in transcriber.results {
                    let at = Date().timeIntervalSince(t0) * 1000
                    var words: [[String: Any]] = []
                    for run in r.text.runs {
                        let t = String(r.text[run.range].characters)
                        guard let tr = run.audioTimeRange else { continue }
                        words.append(["t": t, "from": tr.start.seconds * 1000, "to": tr.end.seconds * 1000])
                    }
                    emit(["track": name, "at": at, "final": r.isFinal, "from": r.range.start.seconds * 1000, "to": r.range.end.seconds * 1000,
                          "text": String(r.text.characters), "words": words])
                }
            } catch { emit(["track": name, "error": "\(error)"]) }
        }
    }
    /// The whole file at the speed it was spoken, each buffer arriving when its last frame would.
    func play(_ t0: Date, pauseMs: Double) async throws {
        let inFmt = file.processingFormat, conv = AVAudioConverter(from: inFmt, to: format)!
        var done: AVAudioFramePosition = 0, quiet = 0.0, spoke = false
        while done < file.length {
            guard let b = AVAudioPCMBuffer(pcmFormat: inFmt, frameCapacity: 4096) else { break }
            try file.read(into: b, frameCount: 4096)
            if b.frameLength == 0 { break }
            done += AVAudioFramePosition(b.frameLength)
            let due = t0.addingTimeInterval(Double(done) / inFmt.sampleRate)
            let wait = due.timeIntervalSinceNow
            if wait > 0, !flatOut { try await Task.sleep(nanoseconds: UInt64(wait * 1e9)) }
            let o = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(Double(b.frameLength) * format.sampleRate / inFmt.sampleRate) + 64)!
            var given = false, err: NSError?
            conv.convert(to: o, error: &err) { _, st in
                if given { st.pointee = .noDataNow; return nil }
                given = true; st.pointee = .haveData; return b
            }
            if o.frameLength > 0 { feed.yield(AnalyzerInput(buffer: o)) }
            if pauseMs > 0, let ch = b.floatChannelData?[0] {
                var s: Float = 0
                for i in 0..<Int(b.frameLength) { s += ch[i] * ch[i] }
                if (s / Float(b.frameLength)).squareRoot() > 0.01 { spoke = true; quiet = 0 } else { quiet += Double(b.frameLength) / inFmt.sampleRate * 1000 }
                if spoke, quiet >= pauseMs { spoke = false; Task { try? await analyzer.finalize(through: nil) } }
            }
        }
        feed.finish()
        try await analyzer.finalizeAndFinishThroughEndOfInput()
    }
}

@main struct Spike {
    static func main() async {
        guard #available(macOS 26.0, *) else { print("SKIP needs macOS 26"); exit(3) }
        var opts: Set<SpeechTranscriber.ReportingOption> = [.volatileResults, .fastResults], pause = 0.0, files: [(String, String)] = []
        var it = CommandLine.arguments.dropFirst().makeIterator()
        while let a = it.next() {
            if a == "--options" {
                let v = it.next() ?? ""
                opts = Set(v.split(separator: ",").compactMap { $0 == "volatile" ? .volatileResults : $0 == "fast" ? .fastResults : nil })
            } else if a == "--flat-out" { flatOut = true }
            else if a == "--pause-ms" { pause = Double(it.next() ?? "") ?? 0 }
            else if let i = a.firstIndex(of: "=") { files.append((String(a[..<i]), String(a[a.index(after: i)...]))) }
        }
        guard let loc = await SpeechTranscriber.supportedLocale(equivalentTo: Locale(identifier: "en-US")),
              await SpeechTranscriber.installedLocales.contains(where: { $0.identifier == loc.identifier }) else {
            print("SKIP this Mac has no on-device speech model for en-US"); exit(3)
        }
        do {
            var lanes: [Lane] = []
            for (n, p) in files { lanes.append(try await Lane(n, p, loc, opts)) }
            var before = rusage(); getrusage(RUSAGE_SELF, &before)
            let t0 = Date().addingTimeInterval(0.2)
            let hears = lanes.map { $0.listen(t0) }
            try await withThrowingTaskGroup(of: Void.self) { g in
                for l in lanes { g.addTask { try await l.play(t0, pauseMs: pause) } }
                try await g.waitForAll()
            }
            for h in hears { await h.value }
            var after = rusage(); getrusage(RUSAGE_SELF, &after)
            let cpu = { (r: rusage) in Double(r.ru_utime.tv_sec + r.ru_stime.tv_sec) + Double(r.ru_utime.tv_usec + r.ru_stime.tv_usec) / 1e6 }
            emit(["done": true, "wall_s": Date().timeIntervalSince(t0), "cpu_s": cpu(after) - cpu(before), "max_rss_mb": Double(after.ru_maxrss) / 1048576])
        } catch { die("\(error)") }
    }
}
