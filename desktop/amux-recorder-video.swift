// The picture of a meeting (MSG-160399): a third track of the native recorder
// (amux-recorder-core.swift) beside the microphone and the Mac's sound.
//
//   PictureSource  where frames come from: ScreenVideoSource (one window, a
//                  display or part of one, through ScreenCaptureKit), or
//                  StandInPicture, a drawn clock for tests.
//   PictureTrack   turns frames into ONE H.264 MP4 cut into pieces: seq 0 is
//                  the header, each later piece starts on a key frame and
//                  holds about 10 s. Joined in order they are one file.
//
// Time is the recording's: a frame is placed by when it was captured, in wall
// time, as the sound is. The file itself starts at 0 on its first frame; the
// first piece's start_ms says where that is in the recording. While the
// picture is off, paused or asleep the last frame stays, and a gap says why.
//
// ScreenCaptureKit sends nothing while the screen does not change, so the last
// frame is repeated every second: a still slide keeps its place, and its
// pieces keep reaching the server.
//
// Everything here is best effort. The sound is never waited on, held or
// stopped from this file; a picture that breaks says so in status() and ends.
//
// Verdicts: recorder_video_started, recorder_video_held, recorder_video_failed,
// recorder_video_piece, recorder_video_frames_dropped, recorder_video_low_disk.

import AVFoundation
import CryptoKit
import Foundation
import VideoToolbox
#if canImport(ScreenCaptureKit) && os(macOS)
import AppKit
import ScreenCaptureKit

/// The picture is dropped, and the sound goes on, with less free disk than this.
let recorderVideoMinFreeBytes: Int64 = 5_000_000_000
let recorderVideoMaxW = 1920, recorderVideoMaxH = 1080

@available(macOS 13.0, *)
protocol PictureSource: AnyObject {
    /// Start, or move to another target. `canvas` is the size every frame must
    /// have, once a first frame fixed it. `done` gets the target in words, or why not.
    func start(_ o: ScreenRecOptions, canvas: (w: Int, h: Int)?, sink: PictureTrack, done: @escaping (Result<String, ScreenPlanError>) -> Void)
    func stop()
}

@available(macOS 13.0, *)
final class PictureTrack: NSObject, RecPicture, AVAssetWriterDelegate {
    let dir: URL
    let startedAt: Int64
    private let source: PictureSource
    private let onSegment: (RecSegment) -> Void
    private let onGap: (RecGap) -> Void
    var onChange: (() -> Void)?
    private let q = DispatchQueue(label: "amux.recorder.video", qos: .default)

    // All of it on q, except what status() reads under the lock.
    private var options: ScreenRecOptions
    private var wanted = true          // false once the person turned it off
    private var starting = false
    private var capturing = false
    private var dead = false
    private var generation = 0         // a late answer from an earlier start is ignored
    private var encoder: VTCompressionSession?
    private var writer: AVAssetWriter?
    private var input: AVAssetWriterInput?
    private var canvas: (w: Int, h: Int)?
    private var originMs: Int64 = 0    // wall time of the first frame, the file's 0
    private var last: CVPixelBuffer?
    private var lastMs: Int64 = 0
    private var pieceStartMs: Int64 = 0
    private var cutNext = false
    private var hole: (from: Int64, why: String)?
    private var hiddenSince: Int64?
    private var inFlight = 0
    private var needKey = false
    private var seq = 0
    private var tick: DispatchSourceTimer?
    private var startTimer: DispatchWorkItem?
    private let lock = NSLock()
    private var shown: [String: Any] = ["state": "starting"]
    private var dropped = 0

    init(dir: URL, startedAt: Int64, options: ScreenRecOptions, source: PictureSource,
         onSegment: @escaping (RecSegment) -> Void, onGap: @escaping (RecGap) -> Void) {
        self.dir = dir; self.startedAt = startedAt; self.options = options; self.source = source
        self.onSegment = onSegment; self.onGap = onGap
        super.init()
    }

    private func show(_ patch: [String: Any?]) {
        lock.lock()
        for (k, v) in patch { if let v = v { shown[k] = v } else { shown.removeValue(forKey: k) } }
        lock.unlock()
        onChange?()
    }
    func status() -> [String: Any] { lock.lock(); defer { lock.unlock() }; return shown }

    // ── on, off, another window ──

    /// Record this target from now on: the first one, one after the picture
    /// was off, or another window while it runs.
    func point(at o: ScreenRecOptions) {
        q.async {
            guard !self.dead else { return }
            self.wanted = true
            self.options = o
            self.begin()
        }
    }

    private func begin() {
        guard !dead, wanted else { return }
        if recorderFreeBytes(dir) < recorderVideoMinFreeBytes { lowDisk(); return }
        generation += 1
        let mine = generation
        starting = !capturing
        show(["state": capturing ? "live" : "starting", "mode": options.mode, "error": nil])
        startTimer?.cancel()
        let late = DispatchWorkItem { [weak self] in
            guard let self = self, self.generation == mine, !self.capturing else { return }
            self.lost("no picture came from the screen", reason: "no_frames")
        }
        startTimer = late
        q.asyncAfter(deadline: .now() + 15, execute: late)
        source.start(options, canvas: canvas, sink: self) { [weak self] r in
            self?.q.async {
                guard let self = self, self.generation == mine else { return }
                switch r {
                // Moving to a window that is gone keeps the one being recorded.
                case .failure(let e): if self.capturing { self.show(["error": e.words]) } else { self.lost(e.words, reason: e.reason) }
                case .success(let target):
                    self.show(["target": target])
                    NSLog("amux-recorder: verdict=recorder_video_started mode=%@ target=%@", self.options.mode, target)
                }
            }
        }
    }

    func hold(_ why: String) {
        q.async {
            if ["off", "not_kept", "low_disk"].contains(why) { self.wanted = false }
            self.pauseCapture(why)
            if !self.dead { self.show(["state": why == "paused" || why == "sleep" ? "paused" : "off"]) }
        }
    }
    func resume() { q.async { if self.wanted, !self.capturing { self.begin() } } }

    /// Stop frames, keep the last one on screen, and let the open piece go.
    private func pauseCapture(_ why: String) {
        generation += 1
        startTimer?.cancel()
        starting = false
        source.stop()
        guard capturing else { return }
        capturing = false
        tick?.cancel(); tick = nil
        endHidden()
        repeatLast(nowMs())
        flush()
        hole = (max(lastMs, originMs), why)
        NSLog("amux-recorder: verdict=recorder_video_held why=%@ pieces=%d", why, seq)
    }

    /// The source ended by itself: its window closed, macOS stopped it. The
    /// track stays open, so another window can be chosen.
    func lost(_ words: String, reason: String) {
        q.async {
            guard !self.dead else { return }
            NSLog("amux-recorder: verdict=recorder_video_failed reason=%@ error=%@", reason, words)
            self.pauseCapture(reason)
            self.wanted = false
            self.show(["state": "lost", "error": words])
        }
    }

    /// The file itself broke: no more picture in this recording.
    private func broke(_ words: String) {
        guard !dead else { return }
        dead = true
        capturing = false
        generation += 1
        startTimer?.cancel()
        tick?.cancel(); tick = nil
        source.stop()
        hole = hole ?? (max(lastMs, originMs), "failed")
        NSLog("amux-recorder: verdict=recorder_video_failed reason=writer error=%@", words)
        show(["state": "lost", "error": "The picture stopped: " + words + ". The sound goes on."])
    }

    private func lowDisk() {
        NSLog("amux-recorder: verdict=recorder_video_low_disk free=%lld", recorderFreeBytes(dir))
        pauseCapture("low_disk")
        wanted = false
        show(["state": "lost", "error": "Less than 5 GB is free on this Mac, so the picture is off. The sound goes on."])
    }

    // ── frames ──

    /// Host clock to wall clock. Read afresh after a sleep or a clock change,
    /// kept otherwise, so frames do not jitter.
    private var clockOffset: Double?
    func wall(host t: CMTime) -> Int64 {
        let now = Double(nowMs()) - CMTimeGetSeconds(CMClockGetTime(CMClockGetHostTimeClock())) * 1000
        if clockOffset == nil || abs(now - clockOffset!) > Double(recorderGapSlackMs) { clockOffset = now }
        return Int64((CMTimeGetSeconds(t) * 1000 + clockOffset!).rounded())
    }

    /// One captured frame, made at `ms` in wall time. From any queue.
    func frame(_ pb: CVPixelBuffer, at ms: Int64) {
        lock.lock()
        let full = inFlight > 8
        if full { dropped += 1 } else { inFlight += 1 }
        let n = dropped
        lock.unlock()
        if full {
            if n % 50 == 1 { NSLog("amux-recorder: verdict=recorder_video_frames_dropped n=%d", n) }
            return
        }
        q.async {
            self.take(pb, ms)
            self.lock.lock(); self.inFlight -= 1; self.lock.unlock()
        }
    }

    private func take(_ pb: CVPixelBuffer, _ ms: Int64) {
        guard !dead, wanted else { return }
        if !capturing {
            guard starting else { return }   // a frame that was on its way when the picture was held
            starting = false
            capturing = true
            startTimer?.cancel()
            startTick()
            show(["state": "live"])
        }
        endHidden()
        if canvas == nil {
            canvas = (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb))
            guard openEncoder() else { return }
            originMs = max(ms, startedAt)
            pieceStartMs = originMs
            show(["w": canvas!.w, "h": canvas!.h])
        }
        if let h = hole {
            // The muxer starts what follows a hole where the last piece ended,
            // so the old picture goes first and holds until this frame.
            if let old = last, ms - h.from > 100 { encode(old, ms - 60, key: true) }
            onGap(RecGap(track: recorderVideoTrack, at_ms: h.from - startedAt, dur_ms: max(0, ms - h.from), why: h.why))
            hole = nil
            pieceStartMs = ms
        }
        last = pb
        encode(pb, ms)
    }

    private func repeatLast(_ ms: Int64) { if let p = last, ms > lastMs { encode(p, ms) } }

    private func startTick() {
        let t = DispatchSource.makeTimerSource(queue: q)
        t.schedule(deadline: .now() + 0.5, repeating: 0.5)
        var n = 0
        t.setEventHandler { [weak self] in
            guard let self = self, self.capturing else { return }
            // A little in the past, so a real frame on its way still fits after it.
            if nowMs() - self.lastMs >= 1000 { self.repeatLast(nowMs() - 100) }
            n += 1
            if n % 20 == 0, recorderFreeBytes(self.dir) < recorderVideoMinFreeBytes { self.lowDisk() }
        }
        t.resume()
        tick = t
    }

    /// The recorded window is minimized: the last frame stays, and a gap says so.
    func hidden(_ on: Bool) {
        q.async {
            guard self.capturing else { return }
            if !on { self.endHidden(); return }
            guard self.hiddenSince == nil else { return }
            self.hiddenSince = nowMs()
            self.show(["state": "hidden"])
        }
    }
    private func endHidden() {
        guard let from = hiddenSince else { return }
        hiddenSince = nil
        onGap(RecGap(track: recorderVideoTrack, at_ms: from - startedAt, dur_ms: nowMs() - from, why: "window_hidden"))
        if capturing { show(["state": "live"]) }
    }

    // ── H.264 ──

    private func openEncoder() -> Bool {
        guard let c = canvas else { return false }
        var s: VTCompressionSession?
        let st = VTCompressionSessionCreate(allocator: nil, width: Int32(c.w), height: Int32(c.h), codecType: kCMVideoCodecType_H264,
                                            encoderSpecification: nil, imageBufferAttributes: nil, compressedDataAllocator: nil,
                                            outputCallback: nil, refcon: nil, compressionSessionOut: &s)
        guard st == noErr, let e = s else { broke("this Mac could not start its video encoder (\(st))"); return false }
        let fps = max(1, min(30, options.fps))
        let props: [(CFString, CFTypeRef)] = [
            (kVTCompressionPropertyKey_RealTime, kCFBooleanTrue),
            (kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse),
            (kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel),
            // 2.5 Mbps at 1080p and 15 frames a second, 4 at 30, less for a smaller picture.
            (kVTCompressionPropertyKey_AverageBitRate, Int(Double(fps > 15 ? 4_000_000 : 2_500_000) * max(0.2, Double(c.w * c.h) / (1920 * 1080))) as CFNumber),
            (kVTCompressionPropertyKey_ExpectedFrameRate, fps as CFNumber),
            (kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, 5 as CFNumber),
        ]
        for (k, v) in props { VTSessionSetProperty(e, key: k, value: v) }
        encoder = e
        return true
    }

    private func encode(_ pb: CVPixelBuffer, _ wallMs: Int64, key: Bool = false) {
        guard let e = encoder, !dead else { return }
        let ms = lastMs == 0 ? max(wallMs, originMs) : max(wallMs, lastMs + 1)
        lastMs = ms
        let cut = key || ms - pieceStartMs >= Int64(recorderSegmentSeconds * 1000)
        if cut { pieceStartMs = ms }
        let st = VTCompressionSessionEncodeFrame(e, imageBuffer: pb, presentationTimeStamp: CMTime(value: ms - originMs, timescale: 1000), duration: .invalid,
                                                 frameProperties: cut || needKey ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil,
                                                 infoFlagsOut: nil) { [weak self] st, _, sb in
            self?.q.async { self?.encoded(st, sb, cut: cut) }
        }
        if st != noErr { broke("the video encoder failed (\(st))") }
    }

    private func encoded(_ st: OSStatus, _ sb: CMSampleBuffer?, cut: Bool) {
        guard !dead else { return }
        guard st == noErr, let sb = sb else {
            if st != noErr { broke("the video encoder failed (\(st))") }
            return   // the encoder skipped a frame
        }
        if writer == nil {
            let w = AVAssetWriter(contentType: .mpeg4Movie)
            w.outputFileTypeProfile = .mpeg4AppleHLS
            w.preferredOutputSegmentInterval = .indefinite   // cut by flushSegment
            w.initialSegmentStartTime = .zero
            w.delegate = self
            let i = AVAssetWriterInput(mediaType: .video, outputSettings: nil, sourceFormatHint: CMSampleBufferGetFormatDescription(sb))
            i.expectsMediaDataInRealTime = true
            w.add(i)
            guard w.startWriting() else { broke(w.error?.localizedDescription ?? "the video file could not be opened"); return }
            w.startSession(atSourceTime: .zero)
            writer = w; input = i
        }
        guard let w = writer, let i = input else { return }
        let att = (CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[CFString: Any]])?.first
        let isKey = !((att?[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false)
        if cut { cutNext = true }
        if needKey, !isKey { return }
        if cutNext, isKey { cutNext = false; w.flushSegment() }
        for _ in 0..<20 where !i.isReadyForMoreMediaData { usleep(5000) }
        guard i.isReadyForMoreMediaData else { needKey = true; return }   // every frame until the next key frame depends on this one
        needKey = false
        if !i.append(sb) { broke(w.error?.localizedDescription ?? "the video file could not be written") }
    }

    /// Everything captured so far becomes a finished piece.
    private func flush() {
        guard let e = encoder else { return }
        VTCompressionSessionCompleteFrames(e, untilPresentationTimeStamp: .invalid)
        // The frames that just came out are queued ahead of this.
        q.async { if !self.dead { self.writer?.flushSegment(); self.cutNext = false } }
    }

    // ── pieces ──

    func assetWriter(_ w: AVAssetWriter, didOutputSegmentData data: Data, segmentType: AVAssetSegmentType, segmentReport: AVAssetSegmentReport?) {
        q.async { self.piece(data, segmentReport?.trackReports.first) }
    }

    private func piece(_ data: Data, _ r: AVAssetSegmentTrackReport?) {
        let name = String(format: "video-%08d.m4s", seq)
        let ms = { (t: CMTime?) -> Int64 in t.map { $0.isNumeric ? Int64((CMTimeGetSeconds($0) * 1000).rounded()) : 0 } ?? 0 }
        let tmp = dir.appendingPathComponent(".tmp-" + name)
        do {
            try data.write(to: tmp)
            try FileManager.default.moveItem(at: tmp, to: dir.appendingPathComponent(name))
        } catch {
            if seq == 0 { broke("its first piece could not be saved (" + error.localizedDescription + ")") }
            NSLog("amux-recorder: verdict=recorder_segment_failed track=video seq=%d error=%@", seq, error.localizedDescription)
            seq += 1
            return
        }
        let seg = RecSegment(track: recorderVideoTrack, seq: seq, start_ms: originMs + ms(r?.earliestPresentationTimeStamp), dur_ms: ms(r?.duration),
                             bytes: Int64(data.count), sha256: SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined(), file: name, uploaded: false)
        seq += 1
        NSLog("amux-recorder: verdict=recorder_video_piece seq=%d at_ms=%lld dur_ms=%lld bytes=%lld", seg.seq, seg.start_ms - startedAt, seg.dur_ms, seg.bytes)
        onSegment(seg)
    }

    func finish(_ done: @escaping () -> Void) {
        q.async {
            let end = nowMs()
            self.wanted = false
            self.pauseCapture("end")
            if let h = self.hole, h.why != "end", end - h.from > recorderGapSlackMs {
                self.onGap(RecGap(track: recorderVideoTrack, at_ms: h.from - self.startedAt, dur_ms: end - h.from, why: h.why))
            }
            self.q.async {   // behind the last frames and their piece
                guard let w = self.writer, !self.dead, w.status == .writing else { done(); return }
                self.input?.markAsFinished()
                w.finishWriting { self.q.async { done() } }
            }
        }
    }
}

// MARK: - The screen

/// One ScreenCaptureKit stream, picture only: the sound is captured once, by
/// MicSource and SystemAudioSource. A new target moves the running stream, on
/// the same canvas, so the file goes on.
@available(macOS 13.0, *)
final class ScreenVideoSource: NSObject, PictureSource, SCStreamOutput, SCStreamDelegate {
    private var stream: SCStream?
    private weak var sink: PictureTrack?
    private var windowID: UInt32?
    private var watch: DispatchSourceTimer?
    private var aliveAt: Int64 = 0
    private let q = DispatchQueue(label: "amux.recorder.screen", qos: .default)

    func start(_ o: ScreenRecOptions, canvas: (w: Int, h: Int)?, sink: PictureTrack, done: @escaping (Result<String, ScreenPlanError>) -> Void) {
        if !CGPreflightScreenCaptureAccess() {
            CGRequestScreenCaptureAccess()
            done(.failure(.init(reason: "permission_missing", words: "macOS has not allowed amux to record the screen. Allow it in System Settings, Privacy & Security, Screen & System Audio Recording, then add the picture again.")))
            return
        }
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: o.mode != "window") { [weak self] content, err in
            self?.q.async {
                guard let self = self else { return }
                guard let c = content else { done(.failure(.init(reason: "no_content", words: err?.localizedDescription ?? "macOS listed nothing to record"))); return }
                let plan: ScreenPlan
                switch screenPlan(o, content: c, maxW: recorderVideoMaxW, maxH: recorderVideoMaxH) {
                case .failure(let e): done(.failure(e)); return
                case .success(let p): plan = p
                }
                let cfg = plan.config
                if let k = canvas { cfg.width = k.w; cfg.height = k.h }
                cfg.scalesToFit = true          // letterboxed: the canvas never changes
                cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                self.sink = sink
                self.windowID = o.mode == "window" ? o.windowID : nil
                self.aliveAt = nowMs()
                let ok = { (e: Error?) in
                    if let e = e { done(.failure(.init(reason: "stream_failed", words: e.localizedDescription))) } else { self.watchWindow(); done(.success(plan.target)) }
                }
                if let s = self.stream {
                    s.updateConfiguration(cfg) { e in
                        if let e = e { ok(e) } else { s.updateContentFilter(plan.filter, completionHandler: ok) }
                    }
                    return
                }
                let s = SCStream(filter: plan.filter, configuration: cfg, delegate: self)
                do { try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: self.q) } catch { ok(error); return }
                self.stream = s
                s.startCapture { e in
                    self.q.async { if e != nil, self.stream === s { self.stream = nil }; ok(e) }
                }
            }
        }
    }

    func stop() {
        q.async {
            self.watch?.cancel(); self.watch = nil
            self.stream?.stopCapture { _ in }
            self.stream = nil
        }
    }

    /// A minimized window sends no frames at all; a still one keeps answering
    /// that nothing changed.
    private func watchWindow() {
        q.async {
            self.watch?.cancel(); self.watch = nil
            guard self.windowID != nil else { return }
            let t = DispatchSource.makeTimerSource(queue: self.q)
            t.schedule(deadline: .now() + 2, repeating: 2)
            t.setEventHandler { [weak self] in
                guard let self = self, let id = self.windowID else { return }
                let info = (CGWindowListCopyWindowInfo([.optionIncludingWindow], id) as? [[String: Any]])?.first
                let on = info?[kCGWindowIsOnscreen as String] as? Bool ?? false
                self.sink?.hidden(!on && nowMs() - self.aliveAt > 3000)
            }
            t.resume()
            self.watch = t
        }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, stream === self.stream,
              let att = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let raw = att.first?[.status] as? Int, let st = SCFrameStatus(rawValue: raw) else { return }
        if st == .complete || st == .idle { aliveAt = nowMs() }
        guard st == .complete, let pb = CMSampleBufferGetImageBuffer(sb), let sink = sink else { return }
        sink.frame(pb, at: sink.wall(host: CMSampleBufferGetPresentationTimeStamp(sb)))
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        q.async {
            guard stream === self.stream else { return }
            self.stream = nil
            self.sink?.lost(self.windowID != nil ? "The recorded window closed. Choose another to go on with the picture." : "macOS stopped the picture: " + error.localizedDescription,
                            reason: self.windowID != nil ? "window_closed" : "stream_stopped")
        }
    }
}

/// Tests: a drawn picture whose 48 blocks spell the wall-clock ms it was made
/// at, 15 times a second, or once for `mode=still`. No screen is read.
@available(macOS 13.0, *)
final class StandInPicture: PictureSource {
    private var timer: DispatchSourceTimer?
    private let q = DispatchQueue(label: "amux.recorder.stand-in", qos: .utility)

    static func draw(_ ms: Int64, _ size: (w: Int, h: Int)) -> CVPixelBuffer? {
        var out: CVPixelBuffer?
        CVPixelBufferCreate(nil, size.w, size.h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &out)
        guard let pb = out else { return nil }
        CVPixelBufferLockBaseAddress(pb, [])
        defer { CVPixelBufferUnlockBaseAddress(pb, []) }
        if let uv = CVPixelBufferGetBaseAddressOfPlane(pb, 1) { memset(uv, 128, CVPixelBufferGetBytesPerRowOfPlane(pb, 1) * CVPixelBufferGetHeightOfPlane(pb, 1)) }
        guard let y = CVPixelBufferGetBaseAddressOfPlane(pb, 0)?.assumingMemoryBound(to: UInt8.self) else { return nil }
        let row = CVPixelBufferGetBytesPerRowOfPlane(pb, 0), bw = size.w / 8, bh = size.h / 6
        for r in 0..<size.h {
            for b in 0..<8 {
                let bit = min(5, r / bh) * 8 + b
                memset(y + r * row + b * bw, ms >> Int64(bit) & 1 == 1 ? 235 : 16, bw)
            }
        }
        return pb
    }

    func start(_ o: ScreenRecOptions, canvas: (w: Int, h: Int)?, sink: PictureTrack, done: @escaping (Result<String, ScreenPlanError>) -> Void) {
        stop()
        if o.mode == "refused" { done(.failure(.init(reason: "permission_missing", words: "macOS has not allowed amux to record the screen."))); return }
        let size = canvas ?? (640, 360)
        let t = DispatchSource.makeTimerSource(queue: q)
        if o.mode == "still" { t.schedule(deadline: .now()) } else { t.schedule(deadline: .now(), repeating: 1.0 / 15) }
        t.setEventHandler { [weak sink] in
            let ms = nowMs()
            if let pb = StandInPicture.draw(ms, size) { sink?.frame(pb, at: ms) }
        }
        q.sync { timer = t }
        t.resume()
        done(.success("stand-in " + o.mode))
    }
    func stop() { q.sync { timer?.cancel(); timer = nil } }
}

// MARK: - The recorder's side

@available(macOS 13.0, *)
extension NativeRecorder {
    /// Add a picture to the recording that is running, or point it at
    /// something else. Returns at once; status()["video"] says how it goes.
    @discardableResult
    func addVideo(_ o: ScreenRecOptions, source: PictureSource? = nil) -> String? {
        guard isActive else { return "nothing is recording" }
        if let e = manifest?.video_error { return e }
        if let p = picture as? PictureTrack { p.point(at: o); return nil }
        var made: PictureTrack?
        let err = attachPicture { dir, zero, seg, gap in
            let t = PictureTrack(dir: dir, startedAt: zero, options: o, source: source ?? ScreenVideoSource(), onSegment: seg, onGap: gap)
            t.onChange = { [weak self] in self?.changed() }
            made = t
            return t
        }
        if err == nil { made?.point(at: o) }
        return err
    }

    /// The sound goes on; what was filmed stays in the recording.
    func dropVideo() { picture?.hold("off") }
}
#endif
