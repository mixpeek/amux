// Screen recording on the Mac (owner, 2026-12-10: "like QuickTime where I can
// screen record a window, or section or entire desktop ... it also captures
// all audio so if im on a call and theyre screen sharing").
//
// The engine only: no app delegate, no page. The Mac app's glue is
// amux-screenrec.swift; desktop/test/screenrec-harness.swift drives this same
// file from the command line for the end-to-end test.
//
// Two ScreenCaptureKit streams share the host clock:
//   - the picture: one display, one window (desktopIndependentWindow, so it
//     records even when covered), or a region of a display (sourceRect);
//   - the sound: everything the Mac plays, display-wide, whichever window is
//     recorded, so a call's other side and their screen-share audio are in it,
//     plus the microphone on macOS 15 and later (captureMicrophone).
// AVAssetWriter writes H.264 + AAC (system and mic as separate tracks) into a
// fragmented .mp4 in the spool, so a crash leaves a file that plays up to its
// last 10 s fragment. On stop the file is uploaded to the server, which files
// it in the configured recordings folder (POST /api/recordings/upload with
// source=mac-window|mac-region|mac-display), and the spool copy is removed
// only after a 2xx.
//
// "Discrete" means amux adds nothing to what is captured or to what anyone on
// a call sees: amux's own windows are excluded from the picture by default and
// no overlay or extra menu bar item appears while recording. macOS's own
// screen-recording indicator and its permission prompt are macOS's, and this
// file never hides, spoofs or works around either.
//
// Verdicts (desktop-app.log, and the server log through
// /api/recordings/screen/events): screen_recording_started,
// screen_recording_stopped, screen_recording_failed (reason=permission_missing,
// no_display, no_window, writer_failed, ...), screen_recording_upload_failed,
// screen_recording_shipped.

import AVFoundation
import CoreMedia
import Foundation
#if os(macOS)
import AppKit
#endif
#if canImport(ScreenCaptureKit)
import ScreenCaptureKit
#endif

/// What was recorded, written beside the video in the spool so an upload
/// that fails (or an app that quits) is retried on the next launch.
struct ScreenRecMeta: Codable {
    var id: String
    var started_at: Int64
    var ended_at: Int64?
    var tz_offset_min: Int
    var device: String
    var source: String          // mac-window, mac-region, mac-display
    var file: String
    var state: String           // recording, stopped, failed
    var tracks: [String]        // video, system, mic
    var width: Int
    var height: Int
    var target: String          // what was recorded, for the log
    var error: String?
    var uploaded: Bool
    var tries: Int?
    var next_try_at: Int64?
    var saved_path: String?
}

func screenRecSpoolRoot() -> URL {
    if let p = ProcessInfo.processInfo.environment["AMUX_SCREENREC_SPOOL"], !p.isEmpty { return URL(fileURLWithPath: p) }
    return recorderSpoolRoot().deletingLastPathComponent().appendingPathComponent("ScreenRecordings")
}

/// The options a start takes, from the page, the menu bar or a test.
struct ScreenRecOptions {
    var mode = "display"        // display, window, region
    var displayID: UInt32?
    var windowID: UInt32?
    /// Region in the display's points, origin at its top left.
    var rect: CGRect?
    var system = true
    var mic = true
    var includeAmux = false
    var fps = 30
    /// The camera bubble's window (amux-screenrec.swift), kept in the picture
    /// while amux's other windows are left out. Display and region only: a
    /// one-window recording has no room for it.
    var cameraWindowID: UInt32?
}

#if canImport(ScreenCaptureKit) && os(macOS)

/// Interleaved float PCM at 48 kHz: every audio buffer is converted to this
/// before AVAssetWriter sees it, so a microphone in any format (mono 44.1 kHz,
/// stereo 96 kHz) cannot fail the writer.
final class ScreenRecAudioTrack {
    let input: AVAssetWriterInput
    let target: AVAudioFormat
    var converter: AVAudioConverter?
    var converterFrom: AVAudioFormat?
    var level: Float = 0
    var samples: Int64 = 0
    init(channels: Int, bitrate: Int) {
        target = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: AVAudioChannelCount(channels), interleaved: true)!
        var layout = AudioChannelLayout()
        layout.mChannelLayoutTag = channels == 1 ? kAudioChannelLayoutTag_Mono : kAudioChannelLayoutTag_Stereo
        let settings: [String: Any] = [
            AVFormatIDKey: kAudioFormatMPEG4AAC, AVSampleRateKey: 48_000, AVNumberOfChannelsKey: channels,
            AVEncoderBitRateKey: bitrate,
            AVChannelLayoutKey: Data(bytes: &layout, count: MemoryLayout<AudioChannelLayout>.size),
        ]
        input = AVAssetWriterInput(mediaType: .audio, outputSettings: settings)
        input.expectsMediaDataInRealTime = true
    }

    /// Convert one captured buffer and append it. Returns false when it was dropped.
    @discardableResult
    func append(_ sb: CMSampleBuffer, from start: CMTime) -> Bool {
        let pts = CMSampleBufferGetPresentationTimeStamp(sb)
        guard pts.isValid, CMTimeCompare(pts, start) >= 0, input.isReadyForMoreMediaData,
              let desc = CMSampleBufferGetFormatDescription(sb),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(desc) else { return false }
        var a = asbd.pointee
        guard let fmt = AVAudioFormat(streamDescription: &a) else { return false }
        let n = AVAudioFrameCount(CMSampleBufferGetNumSamples(sb))
        guard n > 0, let src = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: n) else { return false }
        src.frameLength = n
        guard CMSampleBufferCopyPCMDataIntoAudioBufferList(sb, at: 0, frameCount: Int32(n), into: src.mutableAudioBufferList) == noErr else { return false }
        guard let out = convert(src), let csb = ScreenRecAudioTrack.sampleBuffer(out, pts: pts) else { return false }
        meter(out)
        samples += Int64(out.frameLength)
        return input.append(csb)
    }

    /// Tests: append a buffer that did not come from ScreenCaptureKit.
    @discardableResult
    func append(pcm: AVAudioPCMBuffer, pts: CMTime) -> Bool {
        guard input.isReadyForMoreMediaData, let out = convert(pcm), let csb = ScreenRecAudioTrack.sampleBuffer(out, pts: pts) else { return false }
        meter(out)
        samples += Int64(out.frameLength)
        return input.append(csb)
    }

    func convert(_ src: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        if converter == nil || converterFrom != src.format {
            converter = AVAudioConverter(from: src.format, to: target)
            converterFrom = src.format
        }
        guard let c = converter else { return nil }
        let cap = AVAudioFrameCount(Double(src.frameLength) * target.sampleRate / src.format.sampleRate) + 64
        guard let out = AVAudioPCMBuffer(pcmFormat: target, frameCapacity: cap) else { return nil }
        var fed = false
        var error: NSError?
        let st = c.convert(to: out, error: &error) { _, status in
            if fed { status.pointee = .noDataNow; return nil }
            fed = true
            status.pointee = .haveData
            return src
        }
        guard st != .error, out.frameLength > 0 else { return nil }
        return out
    }

    func meter(_ b: AVAudioPCMBuffer) {
        guard let p = b.floatChannelData?[0] else { return }
        let n = Int(b.frameLength) * Int(target.channelCount)
        var peak: Float = 0
        for i in 0..<n { peak = max(peak, abs(p[i])) }
        level = peak
    }

    static func sampleBuffer(_ b: AVAudioPCMBuffer, pts: CMTime) -> CMSampleBuffer? {
        var fd: CMAudioFormatDescription?
        guard CMAudioFormatDescriptionCreate(allocator: nil, asbd: b.format.streamDescription, layoutSize: 0, layout: nil,
                                             magicCookieSize: 0, magicCookie: nil, extensions: nil, formatDescriptionOut: &fd) == noErr,
              let f = fd else { return nil }
        var timing = CMSampleTimingInfo(duration: CMTime(value: 1, timescale: CMTimeScale(b.format.sampleRate)),
                                        presentationTimeStamp: pts, decodeTimeStamp: .invalid)
        var sb: CMSampleBuffer?
        guard CMSampleBufferCreate(allocator: nil, dataBuffer: nil, dataReady: false, makeDataReadyCallback: nil, refcon: nil,
                                   formatDescription: f, sampleCount: CMItemCount(b.frameLength), sampleTimingEntryCount: 1,
                                   sampleTimingArray: &timing, sampleSizeEntryCount: 0, sampleSizeArray: nil, sampleBufferOut: &sb) == noErr,
              let s = sb else { return nil }
        guard CMSampleBufferSetDataBufferFromAudioBufferList(s, blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
                                                             flags: 0, bufferList: b.audioBufferList) == noErr else { return nil }
        return s
    }
}

/// The pixel size to record at: even for H.264, inside the limits, same shape.
func screenPixels(_ size: CGSize, scale: CGFloat, maxW: Int, maxH: Int) -> (w: Int, h: Int) {
    let w = Double(size.width * scale), h = Double(size.height * scale)
    let k = min(1, Double(maxW) / max(1, w), Double(maxH) / max(1, h))
    let even = { (v: Double) in max(2, Int(v * k) / 2 * 2) }
    return (even(w), even(h))
}

struct ScreenPlanError: Error { var reason: String; var words: String }

/// What to capture and at what size, from the options and what macOS lists:
/// one window, a display, or part of one. The screen recorder and a meeting's
/// picture (amux-recorder-video.swift) both ask here, so they agree on which
/// windows are left out.
@available(macOS 13.0, *)
struct ScreenPlan {
    var filter: SCContentFilter
    var config: SCStreamConfiguration
    var display: SCDisplay
    var target: String
}

@available(macOS 13.0, *)
func screenPlan(_ o: ScreenRecOptions, content c: SCShareableContent, maxW: Int = 3840, maxH: Int = .max) -> Result<ScreenPlan, ScreenPlanError> {
    let me = getpid()
    let mine = c.applications.filter { $0.processID == me }
    guard let disp = c.displays.first(where: { $0.displayID == (o.displayID ?? CGMainDisplayID()) }) ?? c.displays.first else {
        return .failure(.init(reason: "no_display", words: "macOS lists no display to record"))
    }
    let cfg = SCStreamConfiguration()
    let filter: SCContentFilter
    var size: CGSize
    var target: String
    if o.mode == "window" {
        guard let w = c.windows.first(where: { $0.windowID == (o.windowID ?? 0) }) else {
            return .failure(.init(reason: "no_window", words: "that window is gone; pick it again"))
        }
        filter = SCContentFilter(desktopIndependentWindow: w)
        size = w.frame.size
        target = "\(w.owningApplication?.applicationName ?? "?"): \(w.title ?? "")"
    } else {
        let bubble = c.windows.filter { $0.windowID == (o.cameraWindowID ?? 0) }
        if o.cameraWindowID != nil, bubble.isEmpty {
            NSLog("amux-screenrec: verdict=camera_bubble_not_listed window=%u", o.cameraWindowID ?? 0)
        }
        filter = SCContentFilter(display: disp, excludingApplications: o.includeAmux ? [] : mine, exceptingWindows: o.includeAmux ? [] : bubble)
        size = CGSize(width: disp.width, height: disp.height)
        target = "display \(disp.displayID)"
        if o.mode == "region", let r = o.rect {
            let clipped = r.intersection(CGRect(x: 0, y: 0, width: disp.width, height: disp.height))
            guard clipped.width >= 16, clipped.height >= 16 else { return .failure(.init(reason: "bad_region", words: "the region is too small to record")) }
            cfg.sourceRect = clipped
            size = clipped.size
            target += " region \(Int(clipped.minX)),\(Int(clipped.minY)) \(Int(clipped.width))x\(Int(clipped.height))"
        }
    }
    var scale: CGFloat = 2
    if #available(macOS 14.0, *) { scale = CGFloat(filter.pointPixelScale) }
    (cfg.width, cfg.height) = screenPixels(size, scale: scale, maxW: maxW, maxH: maxH)
    cfg.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(max(1, min(60, o.fps))))
    cfg.pixelFormat = kCVPixelFormatType_32BGRA
    cfg.showsCursor = true
    cfg.queueDepth = 6
    cfg.capturesAudio = false
    return .success(ScreenPlan(filter: filter, config: cfg, display: disp, target: target))
}

@available(macOS 13.0, *)
final class ScreenRecorder: NSObject, SCStreamOutput, SCStreamDelegate {
    static let shared = ScreenRecorder()
    private(set) var state = "idle"     // idle, starting, recording, finishing
    var meta: ScreenRecMeta?
    var lastError: String?
    var lastSaved: [String: Any]?
    var onChange: (() -> Void)?
    /// Where the uploads go; the app and the harness set it.
    weak var host: RecorderHost?

    private var writer: AVAssetWriter?
    private var videoIn: AVAssetWriterInput?
    private var system: ScreenRecAudioTrack?
    private var mic: ScreenRecAudioTrack?
    private var videoStream: SCStream?
    private var audioStream: SCStream?
    private let q = DispatchQueue(label: "amux.screenrec.writer")
    private var sessionStart: CMTime?
    private var lastPTS: CMTime = .invalid
    private var frames: Int64 = 0
    private var shipping = false
    private var shipTimer: Timer?

    var isActive: Bool { state == "recording" || state == "starting" }
    static var micAvailable: Bool { if #available(macOS 15.0, *) { return true } else { return false } }

    func changed() { DispatchQueue.main.async { self.onChange?() } }

    func status() -> [String: Any] {
        var s: [String: Any] = ["available": true, "state": state, "mic_available": ScreenRecorder.micAvailable,
                                "permission": CGPreflightScreenCaptureAccess()]
        if let m = meta {
            s["id"] = m.id
            s["source"] = m.source
            s["target"] = m.target
            s["tracks"] = m.tracks
            s["started_at"] = m.started_at
            s["elapsed_ms"] = (m.ended_at ?? nowMs()) - m.started_at
        }
        q.sync {
            s["frames"] = frames
            s["levels"] = ["system": Double(system?.level ?? 0), "mic": Double(mic?.level ?? 0)]
        }
        s["pending_upload"] = pendingIDs().count
        if let e = lastError { s["error"] = e }
        if let l = lastSaved { s["last_saved"] = l }
        return s
    }

    // ── what can be recorded ──

    /// Displays and windows, for the Record tab's picker. amux's own windows
    /// are left out: they are excluded from a recording anyway.
    static func sources(_ done: @escaping ([String: Any]) -> Void) {
        guard CGPreflightScreenCaptureAccess() else {
            done(["permission": false, "displays": [], "windows": [],
                  "error": "macOS has not allowed amux to record the screen: System Settings, Privacy & Security, Screen & System Audio Recording"])
            return
        }
        SCShareableContent.getExcludingDesktopWindows(true, onScreenWindowsOnly: true) { content, err in
            guard let c = content else { done(["permission": true, "displays": [], "windows": [], "error": err?.localizedDescription ?? "no content"]); return }
            let me = getpid()
            let displays: [[String: Any]] = c.displays.enumerated().map { i, d in
                ["id": d.displayID, "name": d.displayID == CGMainDisplayID() ? "Main display" : "Display \(i + 1)", "width": d.width, "height": d.height]
            }
            let windows: [[String: Any]] = c.windows.filter {
                $0.owningApplication?.processID != me && $0.windowLayer == 0 && $0.frame.width >= 80 && $0.frame.height >= 60
            }.map { w in
                ["id": w.windowID, "app": w.owningApplication?.applicationName ?? "", "bundle": w.owningApplication?.bundleIdentifier ?? "",
                 "title": w.title ?? "", "width": Int(w.frame.width), "height": Int(w.frame.height)]
            }
            done(["permission": true, "displays": displays, "windows": windows])
        }
    }

    // ── lifecycle ──

    /// Start recording. `done` gets nil once frames are flowing, or the reason it could not start.
    func start(_ o: ScreenRecOptions, done: @escaping (String?) -> Void) {
        guard state == "idle" else { done("already recording the screen"); return }
        state = "starting"
        lastError = nil
        changed()
        let source = o.mode == "window" ? "mac-window" : o.mode == "region" ? "mac-region" : "mac-display"
        let fail: (String, String) -> Void = { [weak self] reason, words in
            guard let self = self else { return }
            NSLog("amux-screenrec: verdict=screen_recording_failed source=%@ reason=%@ error=%@", source, reason, words)
            self.report(["event": "failed", "source": source, "reason": reason + ": " + words])
            self.teardown()
            self.lastError = words
            self.state = "idle"
            self.changed()
            done(words)
        }
        if !CGPreflightScreenCaptureAccess() {
            // The system's own prompt. Never anything that gets around it.
            CGRequestScreenCaptureAccess()
            fail("permission_missing", "macOS has not allowed amux to record the screen. Allow it in System Settings, Privacy & Security, Screen & System Audio Recording, then start again.")
            return
        }
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: o.mode != "window") { [weak self] content, err in
            DispatchQueue.main.async {
                guard let self = self else { return }
                guard let c = content else { fail("no_content", err?.localizedDescription ?? "macOS listed nothing to record"); return }
                let plan: ScreenPlan
                switch screenPlan(o, content: c) {
                case .failure(let e): fail(e.reason, e.words); return
                case .success(let p): plan = p
                }
                let (disp, cfg, filter, target) = (plan.display, plan.config, plan.filter, plan.target)
                let pw = cfg.width, ph = cfg.height

                let id = "s" + String(nowMs(), radix: 36) + String(Int.random(in: 0..<1_679_616), radix: 36)
                let root = screenRecSpoolRoot()
                try? FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
                let file = root.appendingPathComponent(id + ".mp4")
                guard let w = try? AVAssetWriter(outputURL: file, fileType: .mp4) else { fail("writer_failed", "could not open \(file.path)"); return }
                w.movieFragmentInterval = CMTime(seconds: 10, preferredTimescale: 600)
                let vin = AVAssetWriterInput(mediaType: .video, outputSettings: [
                    AVVideoCodecKey: AVVideoCodecType.h264, AVVideoWidthKey: pw, AVVideoHeightKey: ph,
                    AVVideoCompressionPropertiesKey: [
                        AVVideoAverageBitRateKey: max(1_000_000, min(16_000_000, pw * ph * 3)),
                        AVVideoExpectedSourceFrameRateKey: o.fps, AVVideoMaxKeyFrameIntervalKey: o.fps * 2,
                    ] as [String: Any],
                ])
                vin.expectsMediaDataInRealTime = true
                guard w.canAdd(vin) else { fail("writer_failed", "the writer refused the video track"); return }
                w.add(vin)
                var tracks = ["video"]
                var sys: ScreenRecAudioTrack?
                var mc: ScreenRecAudioTrack?
                if o.system { let t = ScreenRecAudioTrack(channels: 2, bitrate: 128_000); if w.canAdd(t.input) { w.add(t.input); sys = t; tracks.append("system") } }
                let wantMic = o.mic && ScreenRecorder.micAvailable
                if wantMic { let t = ScreenRecAudioTrack(channels: 1, bitrate: 64_000); if w.canAdd(t.input) { w.add(t.input); mc = t; tracks.append("mic") } }
                guard w.startWriting() else { fail("writer_failed", w.error?.localizedDescription ?? "startWriting failed"); return }

                let vs = SCStream(filter: filter, configuration: cfg, delegate: self)
                do { try vs.addStreamOutput(self, type: .screen, sampleHandlerQueue: self.q) } catch { fail("stream_failed", error.localizedDescription); return }
                var aus: SCStream?
                if sys != nil || mc != nil {
                    // The sound comes from the whole display whatever picture is
                    // recorded: the call's other side plays in its own app, not
                    // necessarily in the recorded window.
                    let af = SCContentFilter(display: disp, excludingApplications: [], exceptingWindows: [])
                    let ac = SCStreamConfiguration()
                    ac.capturesAudio = sys != nil
                    ac.excludesCurrentProcessAudio = true
                    ac.sampleRate = 48_000
                    ac.channelCount = 2
                    ac.width = 2
                    ac.height = 2
                    ac.minimumFrameInterval = CMTime(value: 1, timescale: 1)
                    if #available(macOS 15.0, *), mc != nil {
                        ac.captureMicrophone = true
                        if let dev = recorderChosenInputUID() { ac.microphoneCaptureDeviceID = dev }
                    }
                    let s = SCStream(filter: af, configuration: ac, delegate: self)
                    do {
                        if sys != nil { try s.addStreamOutput(self, type: .audio, sampleHandlerQueue: self.q) }
                        if #available(macOS 15.0, *), mc != nil { try s.addStreamOutput(self, type: .microphone, sampleHandlerQueue: self.q) }
                    } catch { fail("stream_failed", error.localizedDescription); return }
                    aus = s
                }
                self.q.sync {
                    self.writer = w; self.videoIn = vin; self.system = sys; self.mic = mc
                    self.sessionStart = nil; self.lastPTS = .invalid; self.frames = 0
                }
                self.videoStream = vs
                self.audioStream = aus
                self.meta = ScreenRecMeta(id: id, started_at: nowMs(), ended_at: nil, tz_offset_min: TimeZone.current.secondsFromGMT() / 60,
                                          device: recorderDeviceName(), source: source, file: file.lastPathComponent, state: "recording",
                                          tracks: tracks, width: pw, height: ph, target: target, error: nil, uploaded: false, tries: 0,
                                          next_try_at: nil, saved_path: nil)
                self.saveMeta()
                vs.startCapture { err in
                    DispatchQueue.main.async {
                        if let e = err { fail("stream_failed", e.localizedDescription); return }
                        aus?.startCapture { aerr in
                            if let a = aerr {
                                NSLog("amux-screenrec: verdict=screen_recording_failed source=%@ reason=audio_failed error=%@", source, a.localizedDescription)
                                DispatchQueue.main.async { self.lastError = "sound: " + a.localizedDescription; self.changed() }
                            }
                        }
                        self.state = "recording"
                        NSLog("amux-screenrec: verdict=screen_recording_started id=%@ source=%@ target=%@ tracks=%@ size=%dx%d",
                              id, source, target, tracks.joined(separator: ","), pw, ph)
                        self.report(["event": "started", "source": source, "id": id, "reason": target])
                        self.changed()
                        done(nil)
                    }
                }
            }
        }
    }

    /// Stop, finish the file and upload it. `done` gets the spool file, or nil.
    func stop(done: ((URL?) -> Void)? = nil) {
        guard state == "recording" || state == "starting", var m = meta else { done?(nil); return }
        state = "finishing"
        changed()
        let streams = [videoStream, audioStream].compactMap { $0 }
        videoStream = nil; audioStream = nil
        let group = DispatchGroup()
        for s in streams { group.enter(); s.stopCapture { _ in group.leave() } }
        group.notify(queue: q) { [weak self] in
            guard let self = self, let w = self.writer else { return }
            let root = screenRecSpoolRoot()
            let file = root.appendingPathComponent(m.file)
            let finish: () -> Void = {
                m.ended_at = nowMs()
                let ok = w.status == .completed
                let bytes = (try? FileManager.default.attributesOfItem(atPath: file.path)[.size] as? Int64) ?? 0
                let durMs = m.ended_at! - m.started_at
                if ok, self.frames > 0 {
                    m.state = "stopped"
                    NSLog("amux-screenrec: verdict=screen_recording_stopped id=%@ source=%@ dur_ms=%lld bytes=%lld frames=%lld path=%@",
                          m.id, m.source, durMs, bytes, self.frames, file.path)
                    self.report(["event": "stopped", "source": m.source, "id": m.id, "dur_ms": durMs, "bytes": bytes, "path": file.path])
                } else {
                    m.state = "failed"
                    m.error = self.frames == 0 ? "no frames arrived" : (w.error?.localizedDescription ?? "the writer did not finish")
                    NSLog("amux-screenrec: verdict=screen_recording_failed id=%@ source=%@ reason=writer_failed error=%@", m.id, m.source, m.error ?? "")
                    self.report(["event": "failed", "source": m.source, "id": m.id, "reason": "writer_failed: " + (m.error ?? "")])
                }
                DispatchQueue.main.async {
                    self.meta = m
                    self.saveMeta()
                    if m.state == "failed" { self.lastError = m.error; try? FileManager.default.removeItem(at: file); self.removeMeta(m.id) }
                    self.teardown()
                    self.state = "idle"
                    self.changed()
                    done?(m.state == "stopped" ? file : nil)
                    if m.state == "stopped" { self.ship() }
                }
            }
            guard w.status == .writing else { finish(); return }
            if self.sessionStart != nil, self.lastPTS.isValid { w.endSession(atSourceTime: self.lastPTS) }
            self.videoIn?.markAsFinished(); self.system?.input.markAsFinished(); self.mic?.input.markAsFinished()
            if self.sessionStart == nil { w.cancelWriting(); finish(); return }
            w.finishWriting(completionHandler: finish)
        }
    }

    private func teardown() {
        q.sync { writer = nil; videoIn = nil; system = nil; mic = nil; sessionStart = nil }
        videoStream = nil; audioStream = nil
    }

    // ── samples (on q) ──

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard let w = writer, w.status == .writing else { return }
        switch type {
        case .screen:
            // Only complete frames carry a picture; an idle frame means nothing changed.
            guard let att = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
                  let raw = att.first?[.status] as? Int, SCFrameStatus(rawValue: raw) == .complete,
                  CMSampleBufferGetImageBuffer(sb) != nil else { return }
            let pts = CMSampleBufferGetPresentationTimeStamp(sb)
            if sessionStart == nil { w.startSession(atSourceTime: pts); sessionStart = pts }
            if let v = videoIn, v.isReadyForMoreMediaData, v.append(sb) { frames += 1; bump(pts) }
        case .audio:
            guard let s = sessionStart, let t = system else { return }
            if t.append(sb, from: s) { bump(CMSampleBufferGetPresentationTimeStamp(sb)) }
        default:
            if #available(macOS 15.0, *), type == .microphone, let s = sessionStart, let t = mic {
                if t.append(sb, from: s) { bump(CMSampleBufferGetPresentationTimeStamp(sb)) }
            }
        }
    }

    private func bump(_ pts: CMTime) { if !lastPTS.isValid || CMTimeCompare(pts, lastPTS) > 0 { lastPTS = pts } }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        DispatchQueue.main.async {
            guard self.isActive else { return }
            let src = self.meta?.source ?? "mac-display"
            NSLog("amux-screenrec: verdict=screen_recording_failed source=%@ reason=stream_stopped error=%@", src, error.localizedDescription)
            self.report(["event": "failed", "source": src, "id": self.meta?.id ?? "", "reason": "stream_stopped: " + error.localizedDescription])
            self.lastError = "macOS stopped the capture: " + error.localizedDescription
            // Keep what was recorded: stop saves the file up to here.
            self.stop()
        }
    }

    // ── spool ──

    private func metaURL(_ id: String) -> URL { screenRecSpoolRoot().appendingPathComponent(id + ".json") }
    func saveMeta() {
        guard let m = meta, let data = try? JSONEncoder().encode(m) else { return }
        try? data.write(to: metaURL(m.id), options: .atomic)
    }
    private func removeMeta(_ id: String) { try? FileManager.default.removeItem(at: metaURL(id)) }
    func loadMeta(_ id: String) -> ScreenRecMeta? {
        guard let d = try? Data(contentsOf: metaURL(id)) else { return nil }
        return try? JSONDecoder().decode(ScreenRecMeta.self, from: d)
    }
    func pendingIDs() -> [String] {
        let names = (try? FileManager.default.contentsOfDirectory(atPath: screenRecSpoolRoot().path)) ?? []
        return names.filter { $0.hasSuffix(".json") }.map { String($0.dropLast(5)) }.filter { $0 != meta?.id || state == "idle" }
    }

    /// A recording the app was killed during: its fragmented file plays up to
    /// the last fragment, so it is closed as stopped and uploaded.
    func recoverInterrupted() {
        for id in pendingIDs() {
            guard var m = loadMeta(id), m.state == "recording" else { continue }
            let f = screenRecSpoolRoot().appendingPathComponent(m.file)
            let bytes = (try? FileManager.default.attributesOfItem(atPath: f.path)[.size] as? Int64) ?? 0
            if bytes == 0 { try? FileManager.default.removeItem(at: f); removeMeta(id); continue }
            m.state = "stopped"
            m.ended_at = m.ended_at ?? ((try? FileManager.default.attributesOfItem(atPath: f.path)[.modificationDate] as? Date).map { Int64($0.timeIntervalSince1970 * 1000) } ?? nowMs())
            if let data = try? JSONEncoder().encode(m) { try? data.write(to: metaURL(id), options: .atomic) }
            NSLog("amux-screenrec: verdict=screen_recording_recovered id=%@ bytes=%lld", id, bytes)
        }
    }

    // ── upload ──

    func startShipping() {
        recoverInterrupted()
        ship()
        shipTimer?.invalidate()
        shipTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in self?.ship() }
    }

    /// Upload every stopped recording the server does not have yet.
    func ship(_ done: (() -> Void)? = nil) {
        guard !shipping, let host = host, let server = host.recorderServer else { done?(); return }
        let ids = pendingIDs().filter { id in
            guard let m = loadMeta(id), m.state == "stopped", !m.uploaded else { return false }
            return (m.next_try_at ?? 0) <= nowMs()
        }
        guard !ids.isEmpty else { done?(); return }
        shipping = true
        host.recorderToken { [weak self] token in
            DispatchQueue.global(qos: .utility).async {
                for id in ids { self?.shipOne(id, server: server, token: token) }
                DispatchQueue.main.async { self?.shipping = false; self?.changed(); done?() }
            }
        }
    }

    private func shipOne(_ id: String, server: URL, token: String?) {
        guard var m = loadMeta(id) else { return }
        let file = screenRecSpoolRoot().appendingPathComponent(m.file)
        var q = URLComponents()
        q.queryItems = [
            .init(name: "id", value: m.id), .init(name: "started_at", value: String(m.started_at)),
            .init(name: "ended_at", value: String(m.ended_at ?? m.started_at)),
            .init(name: "dur_ms", value: String((m.ended_at ?? m.started_at) - m.started_at)),
            .init(name: "tz_offset_min", value: String(m.tz_offset_min)), .init(name: "mime", value: "video/mp4"),
            .init(name: "device", value: m.device), .init(name: "source", value: m.source),
        ]
        let base = server.absoluteString.hasSuffix("/") ? String(server.absoluteString.dropLast()) : server.absoluteString
        guard let url = URL(string: base + "/api/recordings/upload?" + (q.percentEncodedQuery ?? "")) else { return }
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 600
        req.setValue("video/mp4", forHTTPHeaderField: "Content-Type")
        if let t = token { req.setValue("Bearer " + t, forHTTPHeaderField: "Authorization") }
        req.addWebCookies()
        let sem = DispatchSemaphore(value: 0)
        var status = 0
        var obj: [String: Any]?
        var netErr: String?
        let session = URLSession(configuration: .ephemeral, delegate: host?.recorderSessionDelegate(), delegateQueue: nil)
        session.uploadTask(with: req, fromFile: file) { data, resp, e in
            status = (resp as? HTTPURLResponse)?.statusCode ?? 0
            obj = data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
            netErr = e?.localizedDescription
            sem.signal()
        }.resumeSameHost()
        sem.wait()
        session.finishTasksAndInvalidate()
        if (200..<300).contains(status) {
            let path = obj?["path"] as? String ?? ""
            NSLog("amux-screenrec: verdict=screen_recording_shipped id=%@ source=%@ path=%@ bytes=%@", m.id, m.source, path, "\(obj?["bytes"] ?? 0)")
            try? FileManager.default.removeItem(at: file)
            removeMeta(id)
            DispatchQueue.main.async { self.lastSaved = ["id": m.id, "path": path, "file": obj?["file"] ?? "", "bytes": obj?["bytes"] ?? 0, "source": m.source] }
        } else {
            let why = (obj?["error"] as? String) ?? netErr ?? "HTTP \(status)"
            let n = (m.tries ?? 0) + 1
            m.tries = n
            m.next_try_at = nowMs() + Int64(min(1800, 30 << min(n, 6))) * 1000
            m.error = why
            if let data = try? JSONEncoder().encode(m) { try? data.write(to: metaURL(id), options: .atomic) }
            NSLog("amux-screenrec: verdict=screen_recording_upload_failed id=%@ status=%d tries=%d error=%@", m.id, status, n, why)
            report(["event": "failed", "source": m.source, "id": m.id, "reason": "upload_failed: " + why])
            DispatchQueue.main.async { self.lastError = "Saved on this Mac; the upload failed (" + why + ") and is retried." }
        }
    }

    /// One event to the server's log, best effort: never blocks a recording.
    func report(_ body: [String: Any]) {
        guard let host = host, let server = host.recorderServer else { return }
        let base = server.absoluteString.hasSuffix("/") ? String(server.absoluteString.dropLast()) : server.absoluteString
        guard let url = URL(string: base + "/api/recordings/screen/events") else { return }
        host.recorderToken { token in
            var req = URLRequest(url: url)
            req.httpMethod = "POST"
            req.timeoutInterval = 15
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            if let t = token { req.setValue("Bearer " + t, forHTTPHeaderField: "Authorization") }
            req.addWebCookies()
            req.httpBody = try? JSONSerialization.data(withJSONObject: body)
            let session = URLSession(configuration: .ephemeral, delegate: host.recorderSessionDelegate(), delegateQueue: nil)
            session.dataTask(with: req) { _, _, _ in }.resumeSameHost()
            session.finishTasksAndInvalidate()
        }
    }
}

/// The microphone the recorder uses, as the unique id ScreenCaptureKit wants
/// (nil is the system default). Shares the audio recorder's choice.
@available(macOS 14.0, *)
func recorderChosenInputUID() -> String? {
    guard let name = recorderChosenInput(), !name.isEmpty else { return nil }
    let devs = AVCaptureDevice.DiscoverySession(deviceTypes: [.microphone, .external], mediaType: .audio, position: .unspecified).devices
    return devs.first { $0.localizedName == name }?.uniqueID
}
#endif
