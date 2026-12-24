// A recording's sound, sent to amux as it is captured, so its words show while
// they are said (owner, 2026-12-24, MSG-165186). Shared by the Mac and iOS apps.
//
// One LiveSound per sound track takes what the recorder has just written
// (TrackWriter.onPCM, after the write) and posts it every 300 ms as plain 24 kHz
// 16 bit sound to POST /api/recordings/sessions/{id}/sound/{track}. amux hears it
// with the engine chosen in Settings (OpenAI's live model) and sends the words to
// every open page. When amux says it is not listening, or cannot be reached for
// 8 s, Apple's on-device recognizer (LiveScribe) takes over with the sound that
// waited, so a Mac with no network still shows words.
//
// The recording comes first: nothing here touches the audio files, and sound
// that cannot be sent is dropped. The finished transcript fills what is missing.
//
// Verdicts (desktop-app.log): livesound_streaming, livesound_handed_over,
// livesound_ended.

import AVFoundation
import Foundation

/// What waits for amux before the oldest is dropped.
private let soundKeepMs: Int64 = 15_000
/// Unanswered this long, the on-device recognizer takes over.
private let soundGiveUpMs: Int64 = 8_000

final class LiveSound: LiveListener, @unchecked Sendable {
    /// Post one piece: (start in ms, bytes, answer). The answer is the HTTP
    /// status (0 when unreachable) and the JSON.
    typealias Post = (Int64, Data, @escaping (Int, [String: Any]?) -> Void) -> Void

    let track: String
    private let post: Post
    private let makeFallback: () -> LiveListener?
    private let queue: DispatchQueue
    // On `queue` only.
    private var waiting: [(at: Int64, pcm: Data)] = []
    private var open: (at: Int64, pcm: Data)?
    private var held: [(AVAudioPCMBuffer, Int64)] = []   // for the fallback, until amux listens
    private var fallback: LiveListener?
    private var sending = false, over = false, streaming = false, fails = 0
    private var goodAt: Int64 = 0, sentMs: Int64 = 0
    private var finishing: (() -> Void)?

    init(track: String, post: @escaping Post, fallback: @escaping () -> LiveListener?) {
        self.track = track; self.post = post; makeFallback = fallback
        queue = DispatchQueue(label: "amux.livesound.\(track)", qos: .utility)
    }

    /// 48 kHz mono float to 24 kHz 16 bit: every two samples become one.
    static func pack(_ b: AVAudioPCMBuffer) -> Data {
        guard let ch = b.floatChannelData else { return Data() }
        let every = max(1, Int((b.format.sampleRate / 24_000).rounded())), n = Int(b.frameLength) / every
        var out = [Int16](repeating: 0, count: n)
        for i in 0..<n {
            var sum: Float = 0
            for j in 0..<every { sum += ch[0][i * every + j] }
            out[i] = Int16(max(-1, min(1, sum / Float(every))) * 32_767).littleEndian
        }
        return out.withUnsafeBytes { Data($0) }
    }

    /// From the writer's queue. Never waits.
    func feed(_ pcm: AVAudioPCMBuffer, startMs: Int64) {
        queue.async { [weak self] in
            guard let self, self.finishing == nil else { return }
            if let f = self.fallback { f.feed(pcm, startMs: startMs); return }
            if self.over { return }
            if self.goodAt == 0 { self.goodAt = nowMs() }
            if !self.streaming { self.held.append((pcm, startMs)) }
            let d = LiveSound.pack(pcm)
            if let o = self.open, abs(o.at + Int64(o.pcm.count / 48) - startMs) > 60 { self.cut() }   // a pause, or lost sound
            if self.open == nil { self.open = (startMs, d) } else { self.open!.pcm.append(d) }
            if self.open!.pcm.count >= 48 * 300 { self.cut() }
            self.send()
        }
    }

    private func cut() {
        guard let o = open, !o.pcm.isEmpty else { return }
        open = nil
        waiting.append(o)
        while let f = waiting.first, let l = waiting.last, l.at - f.at > soundKeepMs { waiting.removeFirst() }
    }

    private func send() {
        guard !sending, !over, let first = waiting.first else { wrapUp(); return }
        // Everything that waited and follows on goes in one post.
        var body = first.pcm, n = 1
        while n < waiting.count, abs(waiting[n].at - (first.at + Int64(body.count / 48))) <= 60 { body.append(waiting[n].pcm); n += 1 }
        sending = true
        post(max(0, first.at), body) { status, obj in
            self.queue.async {
                self.sending = false
                if self.over { self.wrapUp(); return }
                if (200..<300).contains(status) {
                    if obj?["live"] as? Bool == false { self.handOver("not_live", obj?["why"] as? String ?? ""); return }
                    if !self.streaming {
                        self.streaming = true; self.held = []
                        NSLog("amux-recorder: verdict=livesound_streaming track=%@", self.track)
                    }
                    self.goodAt = nowMs(); self.fails = 0; self.sentMs += Int64(body.count / 48)
                    self.waiting.removeFirst(min(n, self.waiting.count))
                    self.send()
                    return
                }
                self.fails += 1
                if nowMs() - self.goodAt > soundGiveUpMs { self.handOver("unreachable", "status \(status)"); return }
                if self.finishing != nil, self.fails > 2 { self.over = true; self.wrapUp(); return }
                self.queue.asyncAfter(deadline: .now() + .milliseconds(status == 404 ? 300 : 700)) { self.send() }
            }
        }
    }

    /// amux is not listening: the on-device recognizer hears the rest, and what waited.
    private func handOver(_ why: String, _ error: String) {
        over = true
        waiting = []; open = nil
        NSLog("amux-recorder: verdict=livesound_handed_over track=%@ why=%@ sent_ms=%lld error=%@", track, why, sentMs, error)
        if finishing == nil, let f = makeFallback() {
            fallback = f
            for (b, at) in held { f.feed(b, startMs: at) }
        }
        held = []
        wrapUp()
    }

    func settle() { queue.async { self.cut(); self.send(); self.fallback?.settle() } }

    func finish(_ done: @escaping () -> Void) {
        queue.async {
            self.finishing = done
            if self.fallback == nil {
                self.cut()
                self.send()
                self.queue.asyncAfter(deadline: .now() + 3) { self.over = true; self.wrapUp() }
            } else { self.wrapUp() }
        }
    }

    /// Finishing, and nothing is left to send.
    private func wrapUp() {
        guard let done = finishing, !sending || over, over || waiting.isEmpty else { return }
        finishing = nil; over = true; held = []
        // Nothing captured after this is for anyone: finishing stays answered once.
        NSLog("amux-recorder: verdict=livesound_ended track=%@ sent_ms=%lld", track, sentMs)
        if let f = fallback { fallback = nil; f.finish(done) } else { done() }
    }
}
