// Drives the app's own live words (desktop/amux-livescribe-core.swift) through
// the app's own recorder, on sound files, for livescribe-latency.py --scribe
// and livescribe-e2e.py. No window, no microphone, no permission.
//
//   livescribe-harness [--seconds N] [--server URL] [--off] [--pause-at S --pause-for S] name=file.wav ...
//
// Prints one JSON line per change, with `at` on the recording's own clock.
import AVFoundation
import Foundation

final class TestHost: RecorderHost {
    let server: URL?
    init(_ s: String) { server = s.isEmpty ? nil : URL(string: s) }
    var recorderServer: URL? { server }
    func recorderToken(_ go: @escaping (String?) -> Void) { go(ProcessInfo.processInfo.environment["AMUX_TEST_TOKEN"]) }
    final class Trust: NSObject, URLSessionDelegate {
        func urlSession(_ s: URLSession, didReceive c: URLAuthenticationChallenge, completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
            if let t = c.protectionSpace.serverTrust { completionHandler(.useCredential, URLCredential(trust: t)) } else { completionHandler(.performDefaultHandling, nil) }
        }
    }
    func recorderSessionDelegate() -> URLSessionDelegate? { Trust() }
}

func say(_ o: [String: Any]) {
    guard var d = try? JSONSerialization.data(withJSONObject: o, options: [.sortedKeys]) else { return }
    d.append(10); FileHandle.standardOutput.write(d)
}

@main struct Harness {
    static func main() {
        var tracks: [String: String] = [:], seconds = 0.0, server = "", pauseAt = 0.0, pauseFor = 0.0, off = false, options: [String] = []
        var it = CommandLine.arguments.dropFirst().makeIterator()
        while let a = it.next() {
            switch a {
            case "--seconds": seconds = Double(it.next() ?? "") ?? 0
            case "--server": server = it.next() ?? ""
            case "--pause-at": pauseAt = Double(it.next() ?? "") ?? 0
            case "--pause-for": pauseFor = Double(it.next() ?? "") ?? 0
            case "--off": off = true
            case "--options", "--pause-ms": options.append(it.next() ?? "")   // the spike's; the app has no such switches
            default: if let i = a.firstIndex(of: "=") { tracks[String(a[..<i])] = String(a[a.index(after: i)...]) }
            }
        }
        if CommandLine.arguments.contains("--rules") { rules(); return }
        setenv("AMUX_RECORDER_SPEECH", tracks.map { "\($0.key)=\($0.value)" }.joined(separator: ","), 1)
        if off { LiveTranscript.make = { _, _, _ in nil } }
        if seconds == 0 {
            seconds = tracks.values.compactMap { p in (try? AVAudioFile(forReading: URL(fileURLWithPath: p))).map { Double($0.length) / $0.processingFormat.sampleRate } }.max() ?? 0
        }
        let r = NativeRecorder.shared, host = TestHost(server)
        r.host = host
        var ended = false
        r.onLive = { body in
            guard let m = r.manifest ?? last else { return }
            last = m
            let at = nowMs() - m.started_at
            if let e = body["ended"] as? [String: String], !e.isEmpty { say(["ended": e, "at": at]) }
            for s in body["segments"] as? [[String: Any]] ?? [] {
                say(s.merging(["at": at, "from": s["from_ms"]!, "to": s["to_ms"]!]) { a, _ in a })
            }
        }
        var before = rusage(); getrusage(RUSAGE_SELF, &before)
        let t0 = Date()
        if let e = r.start(sources: tracks.keys.sorted().map { $0 == "mic" ? "speech" : "speech2" }) { print("start refused: \(e)"); exit(1) }
        last = r.manifest
        say(["started": r.manifest!.id, "dir": r.dir!.path])
        let ship = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { _ in r.ship() }
        if pauseAt > 0 {
            DispatchQueue.main.asyncAfter(deadline: .now() + pauseAt) { r.pause() }
            DispatchQueue.main.asyncAfter(deadline: .now() + pauseAt + pauseFor) { r.resume() }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds + pauseFor) {
            r.stop()
            ended = true
        }
        // Until the last words are in and, with a server, the recording is filed.
        let limit = Date().addingTimeInterval(seconds + pauseFor + 60)
        while Date() < limit {
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            if ended, r.lastLive?.settled ?? true, server.isEmpty || r.spooledIDs().isEmpty { break }
        }
        ship.invalidate()
        RunLoop.main.run(until: Date().addingTimeInterval(0.3))
        var after = rusage(); getrusage(RUSAGE_SELF, &after)
        let cpu = { (r: rusage) in Double(r.ru_utime.tv_sec + r.ru_stime.tv_sec) + Double(r.ru_utime.tv_usec + r.ru_stime.tv_usec) / 1e6 }
        say(["done": true, "wall_s": Date().timeIntervalSince(t0), "cpu_s": cpu(after) - cpu(before), "max_rss_mb": Double(after.ru_maxrss) / 1048576,
             "spool": recorderSpoolRoot().path, "left": r.spooledIDs().count])
    }
    static var last: RecManifest?

    /// The rules that need no recognizer: which line a result belongs to, when it was said.
    static func rules() {
        var bad = 0
        func check(_ what: String, _ ok: Bool) { say(["rule": what, "ok": ok]); if !ok { bad += 1 } }
        var g = LiveSegmenter(track: "mic")
        let a = g.take(from: 0, to: 900, text: "so the", final: false, conf: nil)
        let b = g.take(from: 40, to: 1800, text: "so the plan is", final: false, conf: nil)
        check("an open line keeps its id and its revision rises", a[0].id == b[0].id && b[0].rev > a[0].rev)
        let c = g.take(from: 0, to: 2000, text: "So the plan is ready.", final: true, conf: 0.9, firstEnd: 300)
        check("settled under the same id", c.count == 1 && c[0].id == a[0].id && c[0].final)
        let d = g.take(from: 2000, to: 9000, text: "Okay, fine.", final: true, conf: 0.9, firstEnd: 8400)
        check("a reply after quiet starts when it was said, not where the last line ended", d[0].from_ms > 7500 && d[0].from_ms < 8400 && d[0].id != c[0].id)
        let e = g.take(from: 9000, to: 15_000, text: "Yes", final: false, conf: nil)
        let f = g.take(from: 9000, to: 16_000, text: "Yes that works", final: false, conf: nil)
        check("an open line does not move as it grows", e[0].from_ms > 14_000 && f[0].from_ms == e[0].from_ms)
        let h = g.restart()
        check("a restart takes away what was left open", h.count == 1 && h[0].id == e[0].id && h[0].text.isEmpty && h[0].final)
        check("and ids after it are new", g.take(from: 16_000, to: 17_000, text: "again", final: false, conf: nil)[0].id.hasPrefix("mic-1-"))
        check("marks alone are not a line", g.take(from: 20_000, to: 21_000, text: ",...", final: true, conf: nil).isEmpty)
        var r = LiveRanges(); r.add(0, 1000); r.add(5000, 6000); r.add(1030, 2000)
        check("covered stretches join", r.list == [[0, 2000], [5000, 6000]])
        var q = LiveSound()
        for ms in stride(from: Int64(10_000), to: 15_000, by: 100) { q.add(ms, ms + 100) }
        q.add(30_000, 30_500)
        check("sound with no words is not called heard, and the quiet around it is", q.quiet(0, 40_000) == [[0, 10_000], [15_000, 40_000]])
        check("inside the sound there is no quiet", q.quiet(11_000, 14_000).isEmpty)
        // The Mac's sound dies 201 s into a call, silently.
        func call(_ secs: Int64, dies: Int64, back: Int64 = .max, mic: Bool = true, playing: Bool = true) -> [Int64] {
            var d = DeadSound(), out: [Int64] = [], heard: Int64 = 0
            for s in stride(from: Int64(0), to: secs, by: 2) {
                if s < dies || s >= back { heard = s * 1000 }
                if d.due(now: s * 1000, heardAt: heard, micAt: mic ? s * 1000 : 0, playing: playing) { out.append(s) }
            }
            return out
        }
        check("a dead track is opened again within 12 s", (call(300, dies: 201).first ?? 0) > 200 && (call(300, dies: 201).first ?? 999) <= 212)
        check("and less and less often while that does not help", call(1600, dies: 200).count <= 9 && call(1600, dies: 200).count >= 5)
        check("not again once it is back", call(1600, dies: 200, back: 214).count == 1)
        check("a quiet Mac is left alone", call(1600, dies: 0, playing: false).isEmpty && call(1600, dies: 0, mic: false).isEmpty)
        exit(bad == 0 ? 0 : 1)
    }
}
