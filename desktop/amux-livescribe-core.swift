// Live words while a recording runs (MSG-160399), shared by the Mac and iOS apps.
//
// One LiveScribe per sound track listens to the same audio the recorder has
// just written (TrackWriter.onPCM, after the write), with Apple's on-device
// recognizer: free, private, and measured by desktop/test/livescribe-latency.py
// at about 0.7 s from a word's end to the screen. `.fastResults` is what makes
// that true: without it the same words took 2 s, and 3.6 s at the 95th percentile.
//
// The recording comes first. The scribe has its own queue and never makes the
// writer wait. If it falls 30 s behind, or its recognizer fails, it stops, says
// so in the log, and the server transcribes what it did not cover from the
// audio pieces (recording_live.rs). Nothing here touches the audio files.
//
// What it sends, to the page at once and to the server
// (POST /api/recordings/sessions/{id}/live):
//   a segment: {id, rev, track, from_ms, to_ms, text, final, conf}
//     id  <track>-<epoch>-<n>. A partial is replaced under the same id, higher
//         rev wins, final settles it, and a final with no text removes it.
//     epoch goes up each time the recognizer is started again.
//   covered: the stretches of each track whose words are all final.
// Times are ms since the recording started, on the recorder's own timeline, so
// they line up with the audio across pauses and gaps.
//
// Asking the recognizer to finish at every short pause was tried: it settles
// text 0.5 s sooner but loses words at the cut and starts the next line with
// ",...". So it is asked only when capture pauses, or after a long quiet.
//
// Verdicts (desktop-app.log): livescribe_started, livescribe_unavailable,
// livescribe_failed, livescribe_behind, livescribe_stalled, livescribe_stopped.

import AVFoundation
import Foundation
import Speech

struct LiveSegment: Codable, Equatable {
    var id: String, rev: Int, track: String
    var from_ms: Int64, to_ms: Int64
    var text: String
    var final: Bool
    var conf: Double?
}

/// Stretches of a track, in ms, kept sorted and joined.
struct LiveRanges: Equatable {
    private(set) var list: [[Int64]] = []
    mutating func add(_ from: Int64, _ to: Int64) {
        guard to > from else { return }
        var a = from, b = to, out: [[Int64]] = []
        for r in list {
            // 50 ms: rounding between neighbouring stretches is not a hole.
            if r[1] + 50 < a || r[0] - 50 > b { out.append(r) } else { a = min(a, r[0]); b = max(b, r[1]) }
        }
        out.append([a, b])
        list = out.sorted { $0[0] < $1[0] }
    }
}

/// Where a track had sound, so silence can be told from words that were missed.
struct LiveSound: Equatable {
    /// Sound with no words this long is not called heard.
    static let minMs: Int64 = 2_000
    private var list: [[Int64]] = []
    /// -46 dBFS: a voice in a quiet room, not the room.
    static let level: Float = 0.005
    mutating func add(_ from: Int64, _ to: Int64) {
        if let l = list.last, from - l[1] <= 1_000 { list[list.count - 1][1] = max(l[1], to) } else { list.append([from, to]) }
    }
    /// What of `from..<to` holds no long stretch of sound.
    func quiet(_ from: Int64, _ to: Int64) -> [[Int64]] {
        var out: [[Int64]] = [], at = from
        for r in list where r[1] - r[0] >= LiveSound.minMs && r[1] > from && r[0] < to {
            if r[0] > at { out.append([at, r[0]]) }
            at = max(at, r[1])
        }
        if to > at { out.append([at, to]) }
        return out
    }
    static func rms(_ b: AVAudioPCMBuffer) -> Float {
        guard let ch = b.floatChannelData?[0], b.frameLength > 0 else { return 0 }
        var sum: Float = 0, n: Float = 0
        for i in stride(from: 0, to: Int(b.frameLength), by: 8) { sum += ch[i] * ch[i]; n += 1 }
        return (sum / n).squareRoot()
    }
}

/// The largest text change waits this long before it is shown again.
let livePartialEveryMs: Int64 = 250
/// Audio the recognizer has not got through. Past this the scribe stops.
let liveMaxBehindMs: Int64 = Int64(ProcessInfo.processInfo.environment["AMUX_LIVESCRIBE_MAX_BEHIND_MS"] ?? "") ?? 30_000
/// Unsettled words with no new result for this long are asked to settle.
let liveSettleMs: Int64 = 8_000

/// Which open segment each result belongs to. Apart from the recognizer so it
/// can be tested without one.
struct LiveSegmenter {
    let track: String
    private(set) var epoch = 0
    private var n = 0
    private var open: [(id: String, rev: Int, from: Int64, said: Int64)] = []
    /// Revisions rise across every segment of the track, so a late copy never wins.
    private var rev = 0
    init(track: String) { self.track = track }

    /// About how long these letters take to say.
    static func spoken(_ t: String) -> Int64 { 200 + 70 * Int64(t.count) }

    /// A recognizer started again: what it left unsettled is removed.
    mutating func restart() -> [LiveSegment] {
        let gone = open.map { o -> LiveSegment in
            rev += 1
            return LiveSegment(id: o.id, rev: rev, track: track, from_ms: o.from, to_ms: o.from, text: "", final: true, conf: nil)
        }
        open = []; epoch += 1; n = 0
        return gone
    }

    /// `from` is where the recognizer's range starts, which is where the last
    /// line ended: the silence before a line belongs to it, and a reply after six
    /// quiet seconds was filed six seconds early, above what it answered. So the
    /// start shown is when its first word was said: from `firstEnd`, the end of
    /// that word, in a settled line, and from the text's length in an open one.
    mutating func take(from: Int64, to: Int64, text raw: String, final: Bool, conf: Double?, firstEnd: Int64? = nil) -> [LiveSegment] {
        // A cut in the audio can leave the next line starting with stray marks.
        let text = String(raw.trimmingCharacters(in: .whitespacesAndNewlines).drop { ",.… ".contains($0) })
        rev += 1
        var out: [LiveSegment] = []
        // A result covers one range; it replaces the open segment that starts there.
        let i = open.firstIndex { abs($0.from - from) <= 100 } ?? (final ? open.firstIndex { $0.from >= from && $0.from < to } : nil)
        if final {
            let first = text.prefix { $0 != " " }
            let said = max(from, min(to, (firstEnd ?? to) - Self.spoken(firstEnd == nil ? text : String(first))))
            let id: String
            if let i { id = open.remove(at: i).id } else {
                if text.isEmpty { return [] }
                id = next()
            }
            out.append(LiveSegment(id: id, rev: rev, track: track, from_ms: said, to_ms: to, text: text, final: true, conf: conf))
            // Anything else open inside the settled range is part of it.
            for o in open where o.from >= from && o.from < to - 100 {
                rev += 1
                out.append(LiveSegment(id: o.id, rev: rev, track: track, from_ms: o.from, to_ms: o.from, text: "", final: true, conf: nil))
            }
            open.removeAll { $0.from >= from && $0.from < to - 100 }
            return out
        }
        if text.isEmpty { return [] }
        let id: String, said: Int64
        if let i { id = open[i].id; said = open[i].said; open[i].rev = rev } else {
            id = next(); said = max(from, to - Self.spoken(text)); open.append((id, rev, from, said))
        }
        out.append(LiveSegment(id: id, rev: rev, track: track, from_ms: said, to_ms: to, text: text, final: false, conf: conf))
        return out
    }
    private mutating func next() -> String { n += 1; return "\(track)-\(epoch)-\(n)" }
}

/// What a recording holds for one track: a scribe, or nothing where the system
/// has no recognizer.
protocol LiveListener: AnyObject {
    func feed(_ pcm: AVAudioPCMBuffer, startMs: Int64)
    func settle()
    func finish(_ done: @escaping () -> Void)
}

@available(macOS 26.0, iOS 26.0, *)
final class LiveScribe: LiveListener, @unchecked Sendable {
    let track: String
    private let queue: DispatchQueue
    private let hints: [String]
    /// Segments that changed, and every stretch settled so far.
    private let emit: ([LiveSegment], LiveRanges) -> Void
    private let ended: (String) -> Void

    private let lock = NSLock()
    private var fedMs: Int64 = 0        // end of the audio handed to feed(), under lock
    private var heardMs: Int64 = 0      // end of the audio the recognizer got through, under lock
    private var waitingMs: Int64 = 0    // handed to feed() and not yet passed on, under lock
    private var dead = false            // under lock

    // On `queue` only.
    private var transcriber: SpeechTranscriber?
    private var analyzer: SpeechAnalyzer?
    private var format: AVAudioFormat?
    private var converter: AVAudioConverter?
    private var input: AsyncStream<AnalyzerInput>.Continuation?
    private var early: [(AVAudioPCMBuffer, Int64)] = []
    private var sentEndMs: Int64 = -1
    private var runs = LiveRanges()       // audio this recognizer was given
    private var covered = LiveRanges()    // of all of them, what is settled
    private var loud = LiveSound()        // where there was sound
    private var segmenter: LiveSegmenter
    private var held: [String: LiveSegment] = [:]
    private var lastShownAt: Int64 = 0, lastResultAt: Int64 = 0, lastSettleAt: Int64 = 0
    private var restarts = 0
    private var unsettled = false, flushDue = false
    private var timer: DispatchSourceTimer?
    private var stopping = false
    private var finalsSent = 0

    init(track: String, hints: [String], emit: @escaping ([LiveSegment], LiveRanges) -> Void, ended: @escaping (String) -> Void) {
        self.track = track; self.hints = hints; self.emit = emit; self.ended = ended
        segmenter = LiveSegmenter(track: track)
        queue = DispatchQueue(label: "amux.livescribe.\(track)", qos: .utility)
        begin()
        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + 1, repeating: 1, leeway: .milliseconds(200))
        t.setEventHandler { [weak self] in self?.tick() }
        t.resume()
        timer = t
    }

    /// From the writer's queue, after the audio is on disk. Never waits.
    func feed(_ pcm: AVAudioPCMBuffer, startMs: Int64) {
        let ms = Int64(Double(pcm.frameLength) / pcm.format.sampleRate * 1000)
        lock.lock()
        let stop = dead
        let behind = max(waitingMs, fedMs - heardMs)
        if !stop { waitingMs += ms; fedMs = max(fedMs, startMs + ms) }
        // The first audio, or the first after a gap, is not "behind".
        if !stop, startMs > fedMs - ms + 1000 || heardMs == 0 { heardMs = max(heardMs, startMs) }
        lock.unlock()
        if stop { return }
        if behind > liveMaxBehindMs { end("behind", "verdict=livescribe_behind track=\(track) behind_ms=\(behind)"); return }
        queue.async { [weak self] in
            guard let self else { return }
            self.pass(pcm, startMs)
            self.lock.lock(); self.waitingMs -= ms; self.lock.unlock()
        }
    }

    private func begin() {
        Task { [weak self, hints] in
            if let why = await liveScribeReady() { self?.end("unavailable: \(why)", "verdict=livescribe_unavailable track=\(self?.track ?? "") error=\(why)"); return }
            guard let loc = await liveScribeLocale() else { self?.end("unavailable", "verdict=livescribe_unavailable error=no_locale"); return }
            let t = SpeechTranscriber(locale: loc, transcriptionOptions: [], reportingOptions: [.volatileResults, .fastResults],
                                      attributeOptions: [.audioTimeRange, .transcriptionConfidence])
            guard let f = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [t]) else {
                self?.end("unavailable", "verdict=livescribe_unavailable error=no_audio_format"); return
            }
            let a = SpeechAnalyzer(modules: [t])
            if !hints.isEmpty {
                let ctx = AnalysisContext()
                ctx.contextualStrings[.general] = Array(hints.prefix(200))
                try? await a.setContext(ctx)
            }
            let (stream, cont) = AsyncStream<AnalyzerInput>.makeStream()
            do {
                try await a.prepareToAnalyze(in: f)
                await a.setVolatileRangeChangedHandler { [weak self] r, _, _ in
                    // Its start is where settled words end, its end is how far it has listened.
                    let from = r.start.seconds, to = r.end.seconds
                    guard from.isFinite, to.isFinite else { return }
                    self?.moved(a, settled: Int64(from * 1000), heard: Int64(to * 1000))
                }
                try await a.start(inputSequence: stream)
            } catch { self?.end("failed", "verdict=livescribe_failed step=start error=\(error.localizedDescription)"); return }
            guard let self else { cont.finish(); await a.cancelAndFinishNow(); return }
            self.queue.async {
                guard !self.isDead else { cont.finish(); Task { await a.cancelAndFinishNow() }; return }
                self.transcriber = t; self.analyzer = a; self.format = f; self.input = cont; self.converter = nil; self.sentEndMs = -1
                self.lastResultAt = nowMs()
                NSLog("amux-recorder: verdict=livescribe_started track=%@ locale=%@ epoch=%d waited=%d", self.track, loc.identifier, self.segmenter.epoch, self.early.count)
                let first = self.early; self.early = []
                for (b, at) in first { self.pass(b, at) }
                self.listen(t, a)
            }
        }
    }

    private func listen(_ t: SpeechTranscriber, _ a: SpeechAnalyzer) {
        Task { [weak self] in
            do {
                for try await r in t.results {
                    var conf = 0.0, chars = 0, wordEnd: Int64?
                    for run in r.text.runs {
                        guard let c = run.transcriptionConfidence else { continue }
                        let len = r.text[run.range].characters.count
                        if wordEnd == nil, let w = run.audioTimeRange { wordEnd = Int64(w.end.seconds * 1000) }
                        conf += c * Double(len); chars += len
                    }
                    let from = Int64(r.range.start.seconds * 1000), to = Int64(r.range.end.seconds * 1000)
                    let text = String(r.text.characters), fin = r.isFinal, firstEnd = wordEnd, c = chars > 0 ? conf / Double(chars) : nil
                    self?.queue.async { self?.result(a, from, to, text, fin, c, firstEnd) }
                }
            } catch {
                self?.queue.async { if self?.analyzer === a { self?.again("verdict=livescribe_failed step=listen error=\(error.localizedDescription)") } }
            }
        }
    }

    // ── on `queue` ──
    private func pass(_ pcm: AVAudioPCMBuffer, _ startMs: Int64) {
        guard let format, let input else { early.append((pcm, startMs)); return }
        if converter == nil || converter?.inputFormat != pcm.format { converter = AVAudioConverter(from: pcm.format, to: format) }
        guard let conv = converter,
              let out = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(Double(pcm.frameLength) * format.sampleRate / pcm.format.sampleRate) + 64) else { return }
        var given = false, err: NSError?
        conv.convert(to: out, error: &err) { _, st in
            if given { st.pointee = .noDataNow; return nil }
            given = true; st.pointee = .haveData; return pcm
        }
        guard err == nil, out.frameLength > 0 else { return }
        let ms = Int64(Double(pcm.frameLength) / pcm.format.sampleRate * 1000)
        // Named only at the start and after a gap: a time that overlaps the audio
        // before it, by rounding, is an error that ends the recognizer.
        if sentEndMs < 0 || startMs - sentEndMs > 150 {
            input.yield(AnalyzerInput(buffer: out, bufferStartTime: CMTime(value: startMs, timescale: 1000)))
            sentEndMs = startMs + ms
        } else {
            input.yield(AnalyzerInput(buffer: out))
            sentEndMs = max(sentEndMs, startMs + ms)
        }
        runs.add(startMs, startMs + ms)
        if LiveSound.rms(pcm) >= LiveSound.level { loud.add(startMs, startMs + ms) }
    }

    private func moved(_ a: SpeechAnalyzer, settled: Int64, heard: Int64) {
        lock.lock(); heardMs = max(heardMs, heard); lock.unlock()
        queue.async { [weak self] in
            guard let self, self.analyzer === a else { return }
            let before = self.covered
            // Listened to is not heard: the other side of a 27-minute call had no
            // words after 3:21 and all of it was called covered (2026-12-24), so
            // the server never transcribed it. Sound is covered by its words
            // (`result`); here only the quiet around it is.
            for r in self.runs.list where r[0] < settled {
                for q in self.loud.quiet(r[0], min(r[1], settled)) { self.covered.add(q[0], q[1]) }
            }
            // With words still open the next final carries this; with none, quiet
            // audio is covered too, or the server would transcribe silence.
            if before != self.covered, !self.unsettled { self.show([]) }
        }
    }

    private func result(_ a: SpeechAnalyzer, _ from: Int64, _ to: Int64, _ text: String, _ fin: Bool, _ conf: Double?, _ firstEnd: Int64?) {
        guard analyzer === a else { return }
        lastResultAt = nowMs()
        restarts = 0
        let segs = segmenter.take(from: from, to: to, text: text, final: fin, conf: conf, firstEnd: fin ? firstEnd : nil)
        unsettled = !fin
        if fin {
            for r in runs.list where r[0] < to { covered.add(max(r[0], min(from, r[1])), min(r[1], to)) }
            for s in segs { held[s.id] = nil }
            show(segs)
        } else {
            for s in segs { held[s.id] = s }
            // The recognizer answers about once a second with several results a
            // few ms apart, each a word longer. Wait for the last of them.
            if !flushDue {
                flushDue = true
                let wait = max(40, livePartialEveryMs - (nowMs() - lastShownAt))
                queue.asyncAfter(deadline: .now() + .milliseconds(Int(wait))) { [weak self] in self?.flushDue = false; self?.flushHeld() }
            }
        }
    }

    private func flushHeld() {
        guard !held.isEmpty else { return }
        let s = held.values.sorted { $0.rev < $1.rev }
        held = [:]
        lastShownAt = nowMs()
        show(s)
    }

    private func show(_ segs: [LiveSegment]) {
        finalsSent += segs.filter { $0.final && !$0.text.isEmpty }.count
        emit(segs, covered)
    }

    private func tick() {
        let now = nowMs()
        if unsettled, !stopping, now - lastResultAt > liveSettleMs, now - lastSettleAt > liveSettleMs { settleNow() }
        // Audio going in and the recognizer not moving at all: start it again.
        // Quiet or music still moves `heardMs`, so neither counts as a stall.
        lock.lock(); let behind = fedMs - heardMs; lock.unlock()
        if analyzer != nil, !stopping, behind > 15_000, now - lastResultAt > 15_000 {
            again("verdict=livescribe_stalled track=\(track) behind_ms=\(behind)")
        }
    }

    private func settleNow() {
        lastSettleAt = nowMs()
        guard let a = analyzer else { return }
        Task { try? await a.finalize(through: nil) }
    }
    /// Capture paused: what was said is settled now.
    func settle() { queue.async { [weak self] in self?.settleNow() } }

    /// Start the recognizer again after a failure, three times before giving up.
    /// What the failed one left unsettled is never marked covered.
    private func again(_ line: String) {
        NSLog("amux-recorder: %@ restarts=%d", line, restarts)
        restarts += 1
        let old = analyzer
        input?.finish(); input = nil; analyzer = nil; transcriber = nil; format = nil
        Task { await old?.cancelAndFinishNow() }
        runs = LiveRanges(); held = [:]; unsettled = false
        let gone = segmenter.restart()
        if !gone.isEmpty { show(gone) }
        lock.lock(); heardMs = fedMs; lock.unlock()
        lastResultAt = nowMs()
        if stopping { return }
        if restarts > 3 { end("failed", "verdict=livescribe_failed track=\(track) step=restarts"); return }
        queue.asyncAfter(deadline: .now() + Double(restarts)) { [weak self] in if let s = self, !s.isDead, !s.stopping { s.begin() } }
    }

    private var isDead: Bool { lock.lock(); defer { lock.unlock() }; return dead }

    /// Give up on live words for this track. The recording and the server carry on.
    private func end(_ why: String, _ line: String) {
        lock.lock(); let was = dead; dead = true; lock.unlock()
        if was { return }
        NSLog("amux-recorder: %@", line)
        ended(why)
        queue.async { [weak self] in
            guard let self else { return }
            self.timer?.cancel(); self.timer = nil
            self.held = [:]; self.early = []
            let gone = self.segmenter.restart()
            if !gone.isEmpty { self.show(gone) }
            self.input?.finish(); self.input = nil
            let a = self.analyzer
            self.analyzer = nil
            Task { await a?.cancelAndFinishNow() }
        }
    }

    /// The recording stopped: settle the last words, then `done`. At most 4 s.
    func finish(_ done: @escaping () -> Void) {
        queue.async { [weak self] in
            guard let self else { done(); return }
            self.stopping = true
            self.lock.lock(); let was = self.dead; self.lock.unlock()
            nonisolated(unsafe) var told = false
            nonisolated(unsafe) let done = done
            let tell: @Sendable () -> Void = { [weak self] in   // on queue
                if told { return }
                told = true
                self?.lock.lock(); self?.dead = true; self?.lock.unlock()
                self?.flushHeld()
                self?.timer?.cancel(); self?.timer = nil
                NSLog("amux-recorder: verdict=livescribe_stopped track=%@ finals=%d covered=%d", self?.track ?? "", self?.finalsSent ?? 0, self?.covered.list.count ?? 0)
                done()
            }
            guard !was, let a = self.analyzer else { tell(); return }
            self.input?.finish()
            self.queue.asyncAfter(deadline: .now() + 4, execute: tell)
            Task {
                try? await a.finalizeAndFinishThroughEndOfInput()
                // The last results are handed over on `queue`; let them land first.
                self.queue.asyncAfter(deadline: .now() + 0.15, execute: tell)
            }
        }
    }
}

@available(macOS 26.0, iOS 26.0, *)
func liveScribeLocale() async -> Locale? {
    if let l = await SpeechTranscriber.supportedLocale(equivalentTo: Locale.current) { return l }
    return await SpeechTranscriber.supportedLocale(equivalentTo: Locale(identifier: "en-US"))
}

/// Nil when this device can transcribe now, else why not. A missing model is
/// Apple's free download; it is asked for, and the next recording has it.
@available(macOS 26.0, iOS 26.0, *)
func liveScribeReady() async -> String? {
    guard let loc = await liveScribeLocale() else { return "no speech model for this language" }
    if await SpeechTranscriber.installedLocales.contains(where: { $0.identifier == loc.identifier }) { return nil }
    let t = SpeechTranscriber(locale: loc, transcriptionOptions: [], reportingOptions: [], attributeOptions: [])
    guard let r = try? await AssetInventory.assetInstallationRequest(supporting: [t]) else { return "no speech model for \(loc.identifier)" }
    Task { try? await r.downloadAndInstall() }
    return "the speech model is downloading"
}

// MARK: - One recording's live words

/// Everything one recording's scribes said: kept on disk beside the audio until
/// the server has it, sent to the page at once and to the server in small posts.
final class LiveTranscript: @unchecked Sendable {
    let id: String
    let startedAt: Int64
    /// {id, segments, ended} for the page, on the main queue.
    var onChange: (([String: Any]) -> Void)?
    private let file: URL
    private let queue = DispatchQueue(label: "amux.livescribe.send", qos: .utility)
    private var listeners: [String: LiveListener] = [:]
    // On `queue` only.
    private var finals: [String: LiveSegment] = [:]
    private var order: [String] = []
    private var waiting: [String: LiveSegment] = [:]
    private var covered: [String: [[Int64]]] = [:]
    private var coveredNew = false, sending = false, refused = false, retryAt: Int64 = 0, postedAt: Int64 = 0, retries = 0, saveDue = false
    private var post: (([String: Any], @escaping (Int, [String: Any]?) -> Void) -> Void)?
    private var settling = 0
    /// While the last words are settling the recording is not finished on the
    /// server, so they reach it first. Read from the upload thread.
    private let settledLock = NSLock()
    private var settledFlag = true
    var settled: Bool { settledLock.lock(); defer { settledLock.unlock() }; return settledFlag }

    static let fileName = "live.json"
    /// Words to expect: the app sets it to the owner's dictionary and worker names.
    static var hints: () -> [String] = { [] }
    /// Tests turn it off to compare the audio, or to stand in another listener.
    static var make: ((String, @escaping ([LiveSegment], LiveRanges) -> Void, @escaping (String) -> Void) -> LiveListener?) = { track, emit, ended in
        if ProcessInfo.processInfo.environment["AMUX_LIVESCRIBE"] == "0" { return nil }
        if #available(macOS 26.0, iOS 26.0, *) { return LiveScribe(track: track, hints: LiveTranscript.hints(), emit: emit, ended: ended) }
        return nil
    }

    init(id: String, startedAt: Int64, dir: URL, post: (([String: Any], @escaping (Int, [String: Any]?) -> Void) -> Void)?) {
        self.id = id; self.startedAt = startedAt; self.post = post
        file = dir.appendingPathComponent(LiveTranscript.fileName)
    }

    /// Listen to one sound track. The hook is called on the writer's queue.
    func attach(_ w: TrackWriter) {
        let t = w.track
        guard let l = LiveTranscript.make(t, { [weak self] segs, cov in self?.took(t, segs, cov) },
                                          { [weak self, weak w] why in w?.shortPieces(); self?.changed([], ended: [t: why]) }) else {
            w.shortPieces()
            // Said once a page can hear it, or words that come slowly have no reason.
            let v = ProcessInfo.processInfo.operatingSystemVersion
            changed([], ended: [t: "unavailable: needs macOS 26, this Mac has \(v.majorVersion).\(v.minorVersion)"])
            return
        }
        listeners[t] = l
        let zero = startedAt
        w.onPCM = { [weak l] pcm, startMs in l?.feed(pcm, startMs: startMs - zero) }
    }

    func settle() { listeners.values.forEach { $0.settle() } }

    /// The recording stopped. Returns at once; `done` runs when the last words are in.
    func finish(_ done: @escaping () -> Void) {
        let all = Array(listeners.values)
        settledLock.lock(); settledFlag = all.isEmpty; settledLock.unlock()
        let g = DispatchGroup()
        for l in all { g.enter(); l.finish { g.leave() } }
        g.notify(queue: queue) {
            self.save()
            self.settledLock.lock(); self.settledFlag = true; self.settledLock.unlock()
            self.listeners = [:]
            done()
        }
    }

    private func took(_ track: String, _ segs: [LiveSegment], _ cov: LiveRanges) {
        queue.async {
            for s in segs {
                self.waiting[s.id] = s
                if s.final, !s.text.isEmpty { if self.finals.updateValue(s, forKey: s.id) == nil { self.order.append(s.id) } }
            }
            if self.covered[track] != cov.list { self.covered[track] = cov.list; self.coveredNew = true }
            if segs.contains(where: { $0.final }) && !self.saveDue {
                self.saveDue = true
                self.queue.asyncAfter(deadline: .now() + 1) { self.save() }
            }
            self.send()
        }
        if !segs.isEmpty { changed(segs) }
    }

    private func changed(_ segs: [LiveSegment], ended: [String: String] = [:]) {
        let body: [String: Any] = ["id": id, "segments": segs.map(LiveTranscript.json), "ended": ended]
        // Why words stopped can be known before the page has heard of the recording,
        // which drops what it does not know: it is told a moment later.
        DispatchQueue.main.asyncAfter(deadline: .now() + (ended.isEmpty ? 0 : 3)) { self.onChange?(body) }
    }

    static func json(_ s: LiveSegment) -> [String: Any] {
        var o: [String: Any] = ["id": s.id, "rev": s.rev, "track": s.track, "from_ms": s.from_ms, "to_ms": s.to_ms, "text": s.text, "final": s.final]
        if let c = s.conf { o["conf"] = (c * 100).rounded() / 100 }
        return o
    }

    private func body(_ segs: [LiveSegment]) -> [String: Any] {
        ["engine": "apple-speech", "sent_at": nowMs(), "segments": segs.map(LiveTranscript.json), "covered": covered]
    }

    /// Every settled word, beside the audio: a crash or a server away for the
    /// whole meeting loses none of them (NativeRecorder sends this file before
    /// it finishes a recording).
    private func save() {
        saveDue = false
        guard !finals.isEmpty || !covered.isEmpty, FileManager.default.fileExists(atPath: file.deletingLastPathComponent().path) else { return }
        guard let d = try? JSONSerialization.data(withJSONObject: body(order.compactMap { finals[$0] })) else { return }
        try? d.write(to: file, options: .atomic)
    }

    /// One post at a time, with everything that changed since the last one.
    private func send() {
        guard let post, !sending, !refused, !waiting.isEmpty || coveredNew else { return }
        let now = nowMs()
        if now < retryAt { return }
        let segs = waiting.values.sorted { $0.rev < $1.rev }
        // A quiet stretch settles about once a second: said every 5 s.
        if segs.isEmpty, now - postedAt < 5_000 { return }
        postedAt = now
        waiting = [:]; coveredNew = false; sending = true
        post(body(segs)) { status, obj in
            self.queue.async {
                self.sending = false
                if (200..<300).contains(status) {
                    self.retries = 0
                    // Live transcription is switched off in amux: stop asking.
                    if obj?["live"] as? Bool == false { self.refused = true; self.listeners.values.forEach { $0.finish {} }; return }
                    self.send()
                    return
                }
                // Not there yet, or away. Settled words wait; a partial is old by then.
                for s in segs where s.final && self.waiting[s.id] == nil { self.waiting[s.id] = s }
                self.coveredNew = true
                self.retries += 1
                let wait = min(30_000, 500 << min(self.retries, 6))
                self.retryAt = nowMs() + Int64(wait)
                self.queue.asyncAfter(deadline: .now() + .milliseconds(wait + 5)) { self.send() }
            }
        }
    }
}

extension NativeRecorder {
    func startLive(_ id: String, _ started: Int64, _ d: URL) {
        let l = LiveTranscript(id: id, startedAt: started, dir: d, post: { [weak self] body, done in
            guard let self, let host = self.host, let server = host.recorderServer else { done(0, nil); return }
            host.recorderToken { [weak self] token in
                guard let self else { done(0, nil); return }
                self.postLive(id, server, token, body, done)
            }
        })
        l.onChange = { [weak self] in self?.onLive?($0) }
        for w in writers.values { l.attach(w) }
        live = l
    }

    func stopLive() {
        guard let l = live else { return }
        live = nil
        lastLive = l
        l.finish { [weak self] in DispatchQueue.main.async { self?.ship() } }
    }

    /// One connection kept open: a new one for every quarter second of words
    /// would spend more on handshakes than on the words.
    private static var liveSession: URLSession?
    private func postLive(_ id: String, _ server: URL, _ token: String?, _ body: [String: Any], _ done: @escaping (Int, [String: Any]?) -> Void) {
        let base = server.absoluteString.hasSuffix("/") ? String(server.absoluteString.dropLast()) : server.absoluteString
        guard let url = URL(string: base + "/api/recordings/sessions/\(id)/live") else { done(0, nil); return }
        DispatchQueue.main.async { [weak self] in
            let s = NativeRecorder.liveSession ?? URLSession(configuration: .ephemeral, delegate: self?.host?.recorderSessionDelegate(), delegateQueue: nil)
            NativeRecorder.liveSession = s
            var req = URLRequest(url: url)
            req.httpMethod = "POST"
            req.timeoutInterval = 10
            if let t = token { req.setValue("Bearer " + t, forHTTPHeaderField: "Authorization") }
            req.addWebCookies()
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = try? JSONSerialization.data(withJSONObject: body)
            s.dataTask(with: req) { data, resp, _ in
                done((resp as? HTTPURLResponse)?.statusCode ?? 0, data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] })
            }.resumeSameHost()
        }
    }

    /// Before a stopped recording is finished: every settled word, once more
    /// and whole, from the file beside the audio. False while the last words
    /// are still settling, or the server cannot be reached.
    func shipLive(_ id: String, _ d: URL, server: URL, token: String?) -> Bool {
        if let l = lastLive, l.id == id, !l.settled { return false }
        let f = d.appendingPathComponent(LiveTranscript.fileName)
        guard let data = try? Data(contentsOf: f) else { return true }
        let (st, _) = request(server, "/api/recordings/sessions/\(id)/live", method: "POST", token: token, body: data)
        if (200..<300).contains(st) || (400..<500).contains(st) {
            // Refused (an older amux, a session already filed): the server
            // transcribes the audio itself, as it always did.
            NSLog("amux-recorder: verdict=livescribe_shipped id=%@ status=%d bytes=%d", id, st, data.count)
            try? FileManager.default.removeItem(at: f)
            return true
        }
        return false
    }
}

/// A sound file played in as a microphone would be, at the speed it was spoken.
/// Tests only: named by AMUX_RECORDER_SPEECH="mic=/a.wav,system=/b.wav", so the
/// whole recorder runs on known words without recording anybody.
final class SpeechFileSource: RecSource {
    let track: String
    private let writer: TrackWriter, url: URL
    private var timer: DispatchSourceTimer?
    static func path(_ track: String) -> String? {
        let env = ProcessInfo.processInfo.environment["AMUX_RECORDER_SPEECH"] ?? ""
        return env.split(separator: ",").first { $0.hasPrefix(track + "=") }.map { String($0.dropFirst(track.count + 1)) }
    }
    init?(track: String, writer: TrackWriter) {
        guard let p = SpeechFileSource.path(track) else { return nil }
        self.track = track; self.writer = writer; url = URL(fileURLWithPath: p)
    }
    private var played: AVAudioFramePosition = 0
    func start() throws {
        let f = try AVAudioFile(forReading: url)
        f.framePosition = min(played, f.length)
        let sr = f.processingFormat.sampleRate, t0 = Date(), first = f.framePosition
        let t = DispatchSource.makeTimerSource(queue: DispatchQueue(label: "amux.recorder.speech"))
        t.schedule(deadline: .now(), repeating: .milliseconds(20))
        t.setEventHandler { [weak self] in
            guard let self else { return }
            while true {
                let pos = self.played
                if Date().timeIntervalSince(t0) * sr < Double(pos - first + 4096) { return }
                guard let b = AVAudioPCMBuffer(pcmFormat: f.processingFormat, frameCapacity: 4096) else { return }
                if f.framePosition < f.length { try? f.read(into: b, frameCount: 4096) }
                // Past the end, a quiet room.
                if b.frameLength < 4096, let ch = b.floatChannelData {
                    for c in 0..<Int(b.format.channelCount) { for i in Int(b.frameLength)..<4096 { ch[c][i] = 0 } }
                    b.frameLength = 4096
                }
                self.played = pos + 4096
                self.writer.append(b, arrivedMs: nowMs(), sourceMs: Double(pos) / sr * 1000)
            }
        }
        t.resume()
        timer = t
    }
    func stop() { timer?.cancel(); timer = nil }
}
