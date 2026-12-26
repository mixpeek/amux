// The native recorder's core, shared by the Mac app and the iOS app
// (MSG-98487, docs/design/recorder.md). The Mac app's glue is
// amux-recorder.swift; the iOS app's is ios/AmuxApp/Sources/RecorderBridge.swift.
//
// The Record tab captured through the page's MediaRecorder, so closing or
// reloading a window ended the recording, quitting ignored it, there was no
// system audio and nothing on screen said a recording was running. This
// recorder belongs to the app delegate, not to a window: windows open, close
// and reload around it.
//
// One rule carries it: audio is on disk, in finished pieces, before anything
// else happens to it. Each track (mic, system) is written by its own serial
// queue as 10 s ADTS AAC segments (48 kHz mono) under
//   ~/Library/Application Support/Amux/Recordings/<id>/
// ADTS is a stream of self-delimiting frames, so the open segment of a
// recording interrupted by a crash still decodes up to its last frame. The
// manifest (every segment with its sha256, start and duration, every gap) is
// rewritten atomically after each segment. Uploading is a separate loop that
// sends finished segments to /api/recordings/sessions and deletes the spool
// only after the server filed the recording; offline, it waits.
//
// Never silent: a buffer arriving late (sleep, a device change, an overloaded
// writer, a pause) is a GAP with a reason, in the manifest and in the filed
// recording's sidecar.
//
// A recording may also carry a picture (MSG-160399, amux-recorder-video.swift):
// a third track, `video`, whose pieces are one MP4 cut every 10 s. The sound
// comes first everywhere: it starts before the picture, is flushed before it,
// and is uploaded on its own lane, so nothing about a picture can hold it.
//
// Verdicts (desktop-app.log): recorder_started, recorder_stopped,
// recorder_gap, recorder_segment_failed, recorder_recovered,
// recorder_source_failed, recorder_shipped, recorder_ship_failed,
// recorder_filed, recorder_piece_gone, recorder_video_given_up,
// recorder_video_kept, recorder_video_slow_stop.

import AVFoundation
import CryptoKit
import Foundation
#if os(macOS)
import AppKit
import AudioToolbox
import CoreAudio
#endif
#if canImport(ScreenCaptureKit)
import ScreenCaptureKit
#endif

let recorderSampleRate: Double = 48_000
/// How long an expected gap's reason waits for the gap (see `pendingSetMs`).
let recorderPendingReasonMs: Int64 = 5000
let recorderSegmentSeconds: Double = Double(ProcessInfo.processInfo.environment["AMUX_RECORDER_SEGMENT_S"] ?? "") ?? 10
/// A buffer starting this long after the last one ended is a gap.
let recorderGapSlackMs: Int64 = 250
/// A delay under this, on a source clock that lost nothing, is late delivery.
let recorderLateMs: Int64 = 1000
/// Buffers waiting for a writer past this many seconds of audio are dropped,
/// and the drop is recorded as a gap. 30 s (about 11 MB at 48 kHz stereo
/// float) rides out a stalled disk: 5 s dropped 10 s of a two-hour test run
/// while the disk was 99% full (2026-10-27).
let recorderMaxBacklogSeconds: Double = 30

func nowMs() -> Int64 { Int64(Date().timeIntervalSince1970 * 1000) }

func recorderDeviceName() -> String {
    #if os(macOS)
    return "Mac " + (Host.current().localizedName ?? "")
    #else
    return ProcessInfo.processInfo.hostName
    #endif
}

struct RecGap: Codable { var track: String; var at_ms: Int64; var dur_ms: Int64; var why: String }
struct RecSegment: Codable {
    var track: String; var seq: Int; var start_ms: Int64; var dur_ms: Int64
    var bytes: Int64; var sha256: String; var file: String; var uploaded: Bool
}
struct RecManifest: Codable {
    var id: String; var started_at: Int64; var tz_offset_min: Int; var device: String
    var tracks: [String]; var state: String; var segments: [RecSegment]; var gaps: [RecGap]
    var ended_at: Int64?; var recovered: Bool; var session_open: Bool; var error: String?
    /// Finish calls the server answered "finishing" (202): it holds the audio
    /// and retries assembly itself, so the app backs off instead of asking
    /// every 5 s forever (2026-10-28). Optional: older manifests decode.
    var finish_tries: Int?; var next_finish_at: Int64?
    /// The picture's upload. video_open: nil until the server was asked to take
    /// one, false when it cannot (an older server). video_error: why the rest
    /// of the picture stays on this device.
    var video_open: Bool?; var video_error: String?; var video_tries: Int?; var video_next_at: Int64?
    /// Pieces whose file is gone, by track: declared lost, never asked for again.
    var gone: [String: [Int]]?

    func has(_ track: String) -> Bool { segments.contains { $0.track == track } }
    /// Sequence numbers of a track the server will not get.
    func lost(_ track: String) -> [Int] {
        let unsent = track == recorderVideoTrack && video_error != nil ? segments.filter { $0.track == track && !$0.uploaded }.map { $0.seq } : []
        return Array(Set(unsent + (gone?[track] ?? []))).sorted()
    }
}

let recorderVideoTrack = "video"
/// The answers that refuse one piece before the picture is given up, and the
/// failures with no refusal in them (offline, a server restarting).
let recorderVideoRefusals = 5
let recorderVideoFailures = 20

/// The picture beside a recording's sound. Best effort by contract: none of
/// these may block the caller, and none of them can fail the recording.
protocol RecPicture: AnyObject {
    /// Stop capturing and send what is there; the track stays open.
    func hold(_ why: String)
    /// Capture again after a hold, unless the person turned the picture off.
    func resume()
    func finish(_ done: @escaping () -> Void)
    func status() -> [String: Any]
}

func recorderFreeBytes(_ d: URL) -> Int64 {
    if let t = ProcessInfo.processInfo.environment["AMUX_RECORDER_TEST_FREE_GB"].flatMap(Double.init) { return Int64(t * 1e9) }
    return ((try? FileManager.default.attributesOfFileSystem(forPath: d.path)[.systemFreeSize]) as? NSNumber)?.int64Value ?? Int64.max
}

func recorderSpoolRoot() -> URL {
    if let p = ProcessInfo.processInfo.environment["AMUX_RECORDER_SPOOL"], !p.isEmpty { return URL(fileURLWithPath: p) }
    let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
        ?? URL(fileURLWithPath: NSHomeDirectory() + "/Library/Application Support")
    return base.appendingPathComponent("Amux/Recordings")
}

func sha256Hex(_ url: URL) -> String {
    guard let h = try? FileHandle(forReadingFrom: url) else { return "" }
    defer { try? h.close() }
    var hasher = SHA256()
    while let chunk = try? h.read(upToCount: 1 << 20), !chunk.isEmpty { hasher.update(data: chunk) }
    return hasher.finalize().map { String(format: "%02x", $0) }.joined()
}

/// What the recorder needs from the app around it: where amux is, the
/// owner token, and how to talk TLS to a self-signed server.
protocol RecorderHost: AnyObject {
    var recorderServer: URL? { get }
    func recorderToken(_ go: @escaping (String?) -> Void)
    func recorderSessionDelegate() -> URLSessionDelegate?
}

// MARK: - One track's writer

/// Writes one track as numbered segments on its own serial queue. Every
/// input format is converted to 48 kHz mono float first, so every segment of
/// every track has the same shape and the server can join them.
final class TrackWriter {
    let track: String
    let dir: URL
    let queue: DispatchQueue
    let outFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: recorderSampleRate, channels: 1, interleaved: false)!
    var converter: AVAudioConverter?
    var converterIn: AVAudioFormat?
    var file: AVAudioFile?
    var tmpURL: URL?
    var seq = 0
    var segFrames: AVAudioFramePosition = 0
    /// On `queue`. Shorter where this device has no recognizer: the server's
    /// words can be no newer than the last piece it was sent.
    var segmentSeconds = recorderSegmentSeconds
    func shortPieces() { queue.async { self.segmentSeconds = min(self.segmentSeconds, 4) } }
    var segStartMs: Int64 = 0
    var lastEndMs: Int64 = 0
    /// lastEndMs before rounding. Summing whole-ms buffer durations lost
    /// ~0.3 ms a buffer, so start_ms ran 50 ms a segment behind the audio.
    var lastEndExactMs: Double = 0
    /// The end of the last buffer on the SOURCE's own clock (sample time, or
    /// presentation time), when the source has one. Loss is a jump on this
    /// clock; a buffer merely delivered late under load is not (a two-hour
    /// test flagged 0.3 to 0.7 s "gaps" that were late deliveries).
    var lastSourceEndMs: Double?
    var pendingReason: String?
    var backlogFrames = 0
    let lock = NSLock()
    var level: Float = 0
    /// When the last buffer with anything in it arrived, and the last as loud as a voice.
    private(set) var aliveAt: Int64 = 0
    private(set) var voiceAt: Int64 = 0
    var onSegment: ((RecSegment) -> Void)?
    var onGap: ((RecGap) -> Void)?
    var onError: ((String) -> Void)?
    /// The audio just written and when it started, for the live words
    /// (amux-livescribe-core.swift). It must return at once.
    var onPCM: ((AVAudioPCMBuffer, Int64) -> Void)?
    let startedAt: Int64

    init(track: String, dir: URL, startedAt: Int64, firstSeq: Int) {
        self.track = track
        self.dir = dir
        self.startedAt = startedAt
        self.seq = firstSeq
        queue = DispatchQueue(label: "amux.recorder.\(track)", qos: .userInitiated)
    }

    /// Called from the capture thread: never blocks it. A backlog past the
    /// limit drops the buffer and records the drop.
    func append(_ buffer: AVAudioPCMBuffer, arrivedMs: Int64, sourceMs: Double? = nil) {
        let frames = Int(buffer.frameLength)
        lock.lock()
        let backlog = backlogFrames
        let over = Double(backlog) / buffer.format.sampleRate > recorderMaxBacklogSeconds
        if !over { backlogFrames += frames }
        lock.unlock()
        if over {
            queue.async { self.pendingReason = "overload" }
            return
        }
        // Level for the meter, computed here because it is cheap.
        if let ch = buffer.floatChannelData?[0], frames > 0 {
            var sum: Float = 0
            for i in stride(from: 0, to: frames, by: 8) { sum += ch[i] * ch[i] }
            level = (sum / Float(max(1, frames / 8))).squareRoot()
            if level > 0.000_01 { aliveAt = arrivedMs }
            if level > 0.005 { voiceAt = arrivedMs }
        }
        queue.async {
            self.write(buffer, arrivedMs: arrivedMs, sourceMs: sourceMs)
            self.lock.lock(); self.backlogFrames -= frames; self.lock.unlock()
        }
    }

    /// Mark the reason for the next gap (sleep, device_change, paused); the
    /// gap itself is measured from the buffers around it.
    func expectGap(_ why: String) { queue.async { self.pendingReason = why; self.pendingSetMs = nowMs() } }
    /// When the expected reason was set. It is kept until a gap uses it, or
    /// for `recorderPendingReasonMs`: audio already in flight when a call
    /// began arrived contiguously and wiped the label, so the silence after
    /// it was filed as "dropped" (iOS runtime test, 2026-10-28).
    var pendingSetMs: Int64 = 0

    private func convert(_ buffer: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        if buffer.format == outFormat { return buffer }
        if converter == nil || converterIn != buffer.format {
            converter = AVAudioConverter(from: buffer.format, to: outFormat)
            converterIn = buffer.format
        }
        guard let conv = converter else { return nil }
        let cap = AVAudioFrameCount(Double(buffer.frameLength) * outFormat.sampleRate / buffer.format.sampleRate) + 64
        guard let out = AVAudioPCMBuffer(pcmFormat: outFormat, frameCapacity: cap) else { return nil }
        var fed = false
        var err: NSError?
        conv.convert(to: out, error: &err) { _, status in
            if fed { status.pointee = .noDataNow; return nil }
            fed = true
            status.pointee = .haveData
            return buffer
        }
        return err == nil ? out : nil
    }

    private func write(_ buffer: AVAudioPCMBuffer, arrivedMs: Int64, sourceMs: Double?) {
        guard let pcm = convert(buffer), pcm.frameLength > 0 else { return }
        let durExactMs = Double(pcm.frameLength) / recorderSampleRate * 1000
        let durMs = Int64(durExactMs.rounded())
        // On the source's clock when it has one and nothing restarted it;
        // across a restart (sleep, device change, pause) the wall clock.
        var startMs = arrivedMs - durMs
        var startExactMs: Double?
        var gapMs: Int64 = 0
        if let src = sourceMs, let prev = lastSourceEndMs, pendingReason == nil {
            gapMs = Int64(src - prev)
            startMs = lastEndMs + max(0, gapMs)
        } else if lastEndMs > 0 {
            gapMs = startMs - lastEndMs
            // Audio already in flight when a call began can arrive late. The
            // source's clock says nothing was lost, so it is no gap, and the
            // reason stays for the silence that follows: a 277 ms delay took
            // the label and the call's 3 s were filed as "dropped" (iOS CI,
            // 2026-12-18). A longer one is real: a clock can stop in sleep.
            if let src = sourceMs, let prev = lastSourceEndMs, abs(src - prev) <= Double(recorderGapSlackMs), gapMs < recorderLateMs {
                gapMs = 0
            }
        }
        lastSourceEndMs = sourceMs.map { $0 + Double(buffer.frameLength) / buffer.format.sampleRate * 1000 }
        if lastEndMs > 0, gapMs > recorderGapSlackMs {
            let g = RecGap(track: track, at_ms: lastEndMs - startedAt, dur_ms: gapMs, why: pendingReason ?? "dropped")
            onGap?(g)
            // A gap ends the segment, so segments stay contiguous inside.
            closeSegment()
            pendingReason = nil
        } else if lastEndMs > 0 && gapMs <= recorderGapSlackMs {
            // Contiguous: the segment timeline follows the audio, not delivery jitter.
            startMs = lastEndMs
            startExactMs = lastEndExactMs
        }
        if pendingReason != nil, nowMs() - pendingSetMs > recorderPendingReasonMs { pendingReason = nil }
        if file == nil { openSegment(startMs: startMs) }
        guard file != nil else { return }
        // No local reference to the file: closeSegment() must hold the last
        // one, so releasing it there finishes the encoder BEFORE the segment
        // is hashed and renamed (a held `let f` left the tail unflushed, and
        // every upload failed its sha check, 2026-10-27).
        do { try file?.write(from: pcm) } catch {
            onError?("writing \(track) segment \(seq): \(error.localizedDescription)")
            NSLog("amux-recorder: verdict=recorder_segment_failed track=%@ seq=%d error=%@", track, seq, error.localizedDescription)
            closeSegment()
            return
        }
        segFrames += AVAudioFramePosition(pcm.frameLength)
        lastEndExactMs = (startExactMs ?? Double(startMs)) + durExactMs
        lastEndMs = Int64(lastEndExactMs.rounded())
        onPCM?(pcm, lastEndMs - durMs)
        if Double(segFrames) >= segmentSeconds * recorderSampleRate { closeSegment() }
    }

    private func openSegment(startMs: Int64) {
        let tmp = dir.appendingPathComponent(String(format: ".tmp-%@-%08d.aac", track, seq))
        let settings: [String: Any] = [AVFormatIDKey: kAudioFormatMPEG4AAC, AVSampleRateKey: recorderSampleRate,
                                       AVNumberOfChannelsKey: 1, AVEncoderBitRateKey: 64_000]
        do {
            file = try AVAudioFile(forWriting: tmp, settings: settings, commonFormat: .pcmFormatFloat32, interleaved: false)
            tmpURL = tmp
            segFrames = 0
            segStartMs = startMs
        } catch {
            onError?("opening \(track) segment: \(error.localizedDescription)")
            NSLog("amux-recorder: verdict=recorder_segment_failed track=%@ seq=%d error=%@", track, seq, error.localizedDescription)
        }
    }

    /// Close the open segment: releasing the AVAudioFile finishes it, then the
    /// rename makes it a finished segment.
    func closeSegment() {
        guard let tmp = tmpURL else { return }
        file = nil
        tmpURL = nil
        let frames = segFrames
        segFrames = 0
        guard frames > 0 else { try? FileManager.default.removeItem(at: tmp); return }
        let final = dir.appendingPathComponent(String(format: "%@-%08d.aac", track, seq))
        do { try FileManager.default.moveItem(at: tmp, to: final) } catch {
            onError?("finishing \(track) segment \(seq): \(error.localizedDescription)")
            return
        }
        let bytes = (try? FileManager.default.attributesOfItem(atPath: final.path)[.size] as? Int64) ?? 0
        let seg = RecSegment(track: track, seq: seq, start_ms: segStartMs, dur_ms: Int64(Double(frames) / recorderSampleRate * 1000),
                             bytes: bytes, sha256: sha256Hex(final), file: final.lastPathComponent, uploaded: false)
        seq += 1
        onSegment?(seg)
    }

    /// Finish everything queued, then the open segment. Blocks the caller.
    func flush() { queue.sync { self.closeSegment() } }
}

// MARK: - Sources

/// When a track of the Mac's sound that has gone dead is opened again.
///
/// Two calls on 2026-12-24 lost the other side at 201 s and 203 s: macOS went on
/// delivering buffers with nothing in them and reported no error, while the call
/// played on through the speakers. So this goes by what is heard. Silence alone is
/// normal (nobody is playing anything); it is wrong when an output device is
/// running and the microphone hears sound.
struct DeadSound {
    static let firstMs: Int64 = 10_000
    static let mostMs: Int64 = 300_000
    private var since: Int64?
    private(set) var wait = DeadSound.firstMs
    private(set) var reopened = 0
    private var lastTry: Int64?

    /// Asked every 2 s. True: open the stream again now.
    mutating func due(now: Int64, heardAt: Int64, micAt: Int64, playing: Bool) -> Bool {
        if now - heardAt < DeadSound.firstMs {
            // Heard for a while since the last try: the next failure starts afresh.
            if let t = lastTry, heardAt - t > 60_000 { wait = DeadSound.firstMs; lastTry = nil }
            since = nil
            return false
        }
        guard playing, now - micAt < 3_000 else { return false }
        if since == nil { since = max(heardAt, now - DeadSound.firstMs) }
        guard let s = since, now - s >= wait else { return false }
        since = now; lastTry = now; reopened += 1
        wait = min(DeadSound.mostMs, wait * 2)
        return true
    }
}

protocol RecSource: AnyObject {
    var track: String { get }
    func start() throws
    func stop()
}

/// CoreAudio's private aggregate devices: an audio engine whose input and
/// output are different devices (AirPods out, a USB mic in) gets one built for
/// it, named CADefaultDeviceAggregate-<pid>-<n> (VPAUAggregateAudioDevice for
/// voice processing), and it goes away when the engine stops. They are nobody's
/// microphone: listed, every take announced "...Aggregate connected" and a take
/// could be pointed at one (owner, 2026-12-22).
func audioDeviceIsInternal(_ name: String) -> Bool {
    name.hasPrefix("CADefaultDeviceAggregate") || name.hasPrefix("VPAUAggregateAudioDevice")
}

#if os(macOS)
/// Every audio input on this Mac a person could choose, by name, with its CoreAudio id.
func recorderInputDevices() -> [(name: String, id: AudioDeviceID)] {
    var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDevices, mScope: kAudioObjectPropertyScopeGlobal,
                                          mElement: kAudioObjectPropertyElementMain)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size) == noErr else { return [] }
    var ids = [AudioDeviceID](repeating: 0, count: Int(size) / MemoryLayout<AudioDeviceID>.size)
    guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &ids) == noErr else { return [] }
    return ids.compactMap { id in
        var streams = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyStreams, mScope: kAudioObjectPropertyScopeInput,
                                                 mElement: kAudioObjectPropertyElementMain)
        var n: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(id, &streams, 0, nil, &n) == noErr, n > 0 else { return nil }
        var nameAddr = AudioObjectPropertyAddress(mSelector: kAudioObjectPropertyName, mScope: kAudioObjectPropertyScopeGlobal,
                                                  mElement: kAudioObjectPropertyElementMain)
        var name: Unmanaged<CFString>?
        var ns = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        guard AudioObjectGetPropertyData(id, &nameAddr, 0, nil, &ns, &name) == noErr, let cf = name?.takeRetainedValue() else { return nil }
        let s = cf as String
        return audioDeviceIsInternal(s) ? nil : (s, id)
    }
}

/// The microphone the person chose (Record tab), else the system default.
/// `AMUX_RECORDER_INPUT_DEVICE` names one for tests: a loopback input that
/// real speech is played into, so the real capture path runs on real audio
/// without recording the room.
func recorderChosenInput() -> String? {
    let env = ProcessInfo.processInfo.environment["AMUX_RECORDER_INPUT_DEVICE"]
    let v = (env?.isEmpty == false ? env : UserDefaults.standard.string(forKey: "recorderInputDevice")) ?? ""
    return v.isEmpty ? nil : v
}
#endif

/// The microphone, through AVAudioEngine. A device change or a wake restarts
/// the engine; the writer measures the gap.
final class MicSource: RecSource {
    let track = "mic"
    let writer: TrackWriter
    var engine = AVAudioEngine()
    var observer: NSObjectProtocol?
    /// When this source last switched the engine to the chosen input. The
    /// switch itself posts a configuration change; taken for a device change,
    /// it restarted the engine, which switched again, four times a second, and
    /// nothing was recorded (2026-10-28).
    var switchedAt: Date?
    /// Set by the tap: a microphone that delivers nothing at all (no
    /// permission for this build, a dead device) is said, never recorded as
    /// silence nobody notices (2026-10-28: a rebuilt app ran two minutes with
    /// zero segments and no error).
    var buffersSeen = 0
    init(writer: TrackWriter) { self.writer = writer }

    func start() throws {
        #if os(macOS)
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .denied, .restricted:
            throw NSError(domain: "amux.recorder", code: 4, userInfo: [NSLocalizedDescriptionKey:
                "the microphone is off for amux: allow it in System Settings, Privacy & Security, Microphone"])
        case .notDetermined:
            // Asks once; the answer is kept for every later build (the app's
            // signing requirement is its bundle id, build-desktop.sh).
            AVCaptureDevice.requestAccess(for: .audio) { ok in
                NSLog("amux-recorder: verdict=recorder_mic_permission granted=%d", ok ? 1 : 0)
            }
        default: break
        }
        #endif
        let input = engine.inputNode
        #if os(macOS)
        if let want = recorderChosenInput() {
            guard let dev = recorderInputDevices().first(where: { $0.name == want }), let unit = input.audioUnit else {
                throw NSError(domain: "amux.recorder", code: 2, userInfo: [NSLocalizedDescriptionKey: "the microphone \(want) is not connected"])
            }
            var id = dev.id
            let st = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &id,
                                          UInt32(MemoryLayout<AudioDeviceID>.size))
            if st != noErr {
                throw NSError(domain: "amux.recorder", code: 3, userInfo: [NSLocalizedDescriptionKey: "could not switch to the microphone \(want) (\(st))"])
            }
            switchedAt = Date()
            NSLog("amux-recorder: verdict=recorder_input_device device=%@", want)
        }
        #endif
        let fmt = input.outputFormat(forBus: 0)
        guard fmt.sampleRate > 0, fmt.channelCount > 0 else {
            throw NSError(domain: "amux.recorder", code: 1, userInfo: [NSLocalizedDescriptionKey: "no microphone input is available"])
        }
        input.removeTap(onBus: 0)
        input.installTap(onBus: 0, bufferSize: 4096, format: fmt) { [weak self] buf, when in
            let src = when.isSampleTimeValid ? Double(when.sampleTime) / fmt.sampleRate * 1000 : nil
            self?.buffersSeen += 1
            self?.writer.append(buf, arrivedMs: nowMs(), sourceMs: src)
        }
        engine.prepare()
        try engine.start()
        let seenAtStart = buffersSeen
        DispatchQueue.main.asyncAfter(deadline: .now() + 4) { [weak self] in
            guard let self = self, self.engine.isRunning, self.buffersSeen == seenAtStart else { return }
            let why = "the microphone gives no audio. If amux was just updated, allow it again in System Settings, Privacy & Security, Microphone"
            NSLog("amux-recorder: verdict=recorder_no_input track=mic error=%@", why)
            self.writer.onError?(why)
        }
        if observer == nil {
            observer = NotificationCenter.default.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main) { [weak self] _ in
                guard let self = self else { return }
                if let t = self.switchedAt, Date().timeIntervalSince(t) < 2 {
                    NSLog("amux-recorder: verdict=recorder_own_switch_ignored track=mic running=%d", self.engine.isRunning ? 1 : 0)
                    if !self.engine.isRunning { self.rearm() }
                    return
                }
                self.restart(why: "device_change")
            }
        }
    }

    /// The tap again at the input's current format, and start: no device switch.
    func rearm() {
        let input = engine.inputNode
        let fmt = input.outputFormat(forBus: 0)
        guard fmt.sampleRate > 0, fmt.channelCount > 0 else { restart(why: "device_change"); return }
        input.removeTap(onBus: 0)
        input.installTap(onBus: 0, bufferSize: 4096, format: fmt) { [weak self] buf, when in
            let src = when.isSampleTimeValid ? Double(when.sampleTime) / fmt.sampleRate * 1000 : nil
            self?.buffersSeen += 1   // the no-audio watchdog counts these too (land gate review F1)
            self?.writer.append(buf, arrivedMs: nowMs(), sourceMs: src)
        }
        engine.prepare()
        do { try engine.start() } catch { restart(why: "device_change") }
    }

    func restart(why: String) {
        writer.expectGap(why)
        NSLog("amux-recorder: verdict=recorder_gap track=mic why=%@ restarting=1", why)
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        engine = AVAudioEngine()
        if let o = observer { NotificationCenter.default.removeObserver(o); observer = nil }
        do { try start() } catch {
            NSLog("amux-recorder: verdict=recorder_source_failed track=mic error=%@ retry_s=2", error.localizedDescription)
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak self] in self?.restart(why: why) }
        }
    }

    func stop() {
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        if let o = observer { NotificationCenter.default.removeObserver(o); observer = nil }
    }
}

/// A synthetic 440 Hz tone for tests: the same writer, segments, manifest,
/// gaps and upload as the microphone, with no permission prompt. Selected
/// only by name (`sources=tone`).
final class ToneSource: RecSource {
    let track: String
    let writer: TrackWriter
    var timer: DispatchSourceTimer?
    var phase: Double = 0
    var stalledUntil: Date = .distantPast
    /// Sound only in the first 100 ms of each wall-clock second, so a test can
    /// tell when a sample was made (`sources=beep`).
    let beeps: Bool
    init(track: String, writer: TrackWriter, beeps: Bool = false) { self.track = track; self.writer = writer; self.beeps = beeps }

    func start() throws {
        let t = DispatchSource.makeTimerSource(queue: DispatchQueue(label: "amux.recorder.tone"))
        let sr = 44_100.0
        let fmt = AVAudioFormat(standardFormatWithSampleRate: sr, channels: 2)!
        t.schedule(deadline: .now(), repeating: .milliseconds(100))
        let t0 = Date()
        var produced: Double = 0   // frames, on the source's own clock
        t.setEventHandler { [weak self] in
            guard let self = self else { return }
            let due = Date().timeIntervalSince(t0) * sr
            if Date() < self.stalledUntil { return }
            // Like a device's own buffer: a late timer tick catches up; a
            // stall (a simulated sleep) jumps the clock, which is a gap.
            if due - produced > sr * 2 { produced = due - sr / 10 }
            while due - produced >= sr / 10 {
                let n = AVAudioFrameCount(sr / 10)
                guard let b = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: n) else { return }
                b.frameLength = n
                for i in 0..<Int(n) {
                    let on = !self.beeps || (t0.timeIntervalSince1970 + (produced + Double(i)) / sr).truncatingRemainder(dividingBy: 1) < 0.1
                    let v = on ? Float(sin(self.phase) * 0.2) : 0
                    self.phase += 2 * .pi * 440 / sr
                    b.floatChannelData![0][i] = v
                    b.floatChannelData![1][i] = v
                }
                self.writer.append(b, arrivedMs: nowMs(), sourceMs: produced / sr * 1000)
                produced += Double(n)
            }
        }
        t.resume()
        timer = t
    }

    /// Tests: produce nothing for `seconds`, the way a sleeping Mac does.
    func stall(_ seconds: Double) { stalledUntil = Date().addingTimeInterval(seconds) }
    func stop() { timer?.cancel(); timer = nil }
}

#if canImport(ScreenCaptureKit) && os(macOS)
/// Everything the Mac plays (Zoom, Meet, FaceTime), through ScreenCaptureKit's
/// audio stream. macOS 13 and later, and the Screen Recording permission.
@available(macOS 13.0, *)
final class SystemAudioSource: NSObject, RecSource, SCStreamOutput, SCStreamDelegate {
    let track = "system"
    let writer: TrackWriter
    var stream: SCStream?
    let queue = DispatchQueue(label: "amux.recorder.system")
    var onFailure: ((String) -> Void)?
    /// Sound again after a failure.
    var onBack: (() -> Void)?
    /// Stopped here, by a pause or the end: a stream that ends then stays ended.
    private var wanted = false
    private var tries = 0
    /// When the microphone last heard a voice (NativeRecorder sets it).
    var micAt: () -> Int64 = { 0 }
    private var dead = DeadSound()
    private var watch: DispatchSourceTimer?
    private var opening = false, startedAt: Int64 = 0, reopenedAt: Int64 = 0
    init(writer: TrackWriter) { self.writer = writer }

    func start() throws {
        wanted = true
        startedAt = nowMs()
        try open()
        let t = DispatchSource.makeTimerSource(queue: .main)
        t.schedule(deadline: .now() + 2, repeating: 2, leeway: .milliseconds(500))
        t.setEventHandler { [weak self] in self?.look() }
        t.resume()
        watch?.cancel(); watch = t
    }

    /// On main, every 2 s: is this track dead while a call plays?
    private func look() {
        guard wanted, !opening else { return }
        let heard = max(writer.aliveAt, startedAt)
        if reopenedAt > 0, writer.aliveAt > reopenedAt {
            NSLog("amux-recorder: verdict=recorder_sound_back track=system after_ms=%lld", writer.aliveAt - reopenedAt)
            reopenedAt = 0
        }
        guard dead.due(now: nowMs(), heardAt: heard, micAt: micAt(), playing: Self.outputRunning()) else { return }
        NSLog("amux-recorder: verdict=recorder_sound_dead track=system silent_ms=%lld reopening=%d", nowMs() - heard, dead.reopened)
        opening = true
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            guard let self else { return }
            let old = self.stream
            do { try self.open(); old?.stopCapture { _ in } } catch {
                NSLog("amux-recorder: verdict=recorder_source_failed track=system step=reopen error=%@", error.localizedDescription)
            }
            if !self.wanted { self.stream?.stopCapture { _ in }; self.stream = nil }
            DispatchQueue.main.async { self.opening = false; self.reopenedAt = nowMs() }
        }
    }

    /// Some app is playing through the default output, or holds it open to.
    static func outputRunning() -> Bool {
        var a = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var id = AudioObjectID(0), n = UInt32(MemoryLayout<AudioObjectID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &n, &id) == noErr, id != 0 else { return false }
        a.mSelector = kAudioDevicePropertyDeviceIsRunningSomewhere
        var on: UInt32 = 0; n = UInt32(MemoryLayout<UInt32>.size)
        return AudioObjectGetPropertyData(id, &a, 0, nil, &n, &on) == noErr && on != 0
    }

    private func open() throws {
        // Without the permission ScreenCaptureKit lists no display, which read
        // as "no display to capture system audio from" (2026-11-08).
        if !CGPreflightScreenCaptureAccess() {
            CGRequestScreenCaptureAccess()
            throw NSError(domain: "amux.recorder", code: 5, userInfo: [NSLocalizedDescriptionKey:
                "the other side of a call is recorded with Screen Recording: allow amux in System Settings, Privacy & Security, Screen & System Audio Recording, then record again"])
        }
        let done = DispatchSemaphore(value: 0)
        var failure: Error?
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { content, err in
            defer { done.signal() }
            guard let content = content, let display = content.displays.first else {
                // No display and no error is what a missing Screen Recording
                // permission returns when the preflight above could not tell
                // (an app started by another process is judged by that one).
                failure = err ?? NSError(domain: "amux.recorder", code: 2, userInfo: [NSLocalizedDescriptionKey:
                    "macOS lists no display to capture the call's sound from, which is what a missing Screen Recording permission looks like: allow amux in System Settings, Privacy & Security, Screen & System Audio Recording, then record again"])
                return
            }
            let filter = SCContentFilter(display: display, excludingApplications: [], exceptingWindows: [])
            let cfg = SCStreamConfiguration()
            cfg.capturesAudio = true
            cfg.excludesCurrentProcessAudio = true
            cfg.sampleRate = Int(recorderSampleRate)
            cfg.channelCount = 1
            // The video half is required by the API; keep it as small and slow as allowed.
            cfg.width = 2
            cfg.height = 2
            cfg.minimumFrameInterval = CMTime(value: 1, timescale: 1)
            let s = SCStream(filter: filter, configuration: cfg, delegate: self)
            do {
                try s.addStreamOutput(self, type: .audio, sampleHandlerQueue: self.queue)
                // The one 2x2 picture a second the stream makes whatever is asked
                // for. Nobody took them, and the sound died after about 200.
                try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: self.queue)
                self.stream = s
            } catch { failure = error }
        }
        done.wait()
        if let f = failure { throw f }
        stream?.startCapture { [weak self] err in
            if let err = err {
                NSLog("amux-recorder: verdict=recorder_source_failed track=system error=%@", err.localizedDescription)
                self?.onFailure?(err.localizedDescription)
                self?.again(err)
            }
        }
    }

    /// macOS ends the stream when a display goes or the capture service
    /// restarts. It was never opened again, so the other side of the call was
    /// silence from then on. Six tries, 2 s to 30 s apart; audio resets them.
    /// Somebody who pressed Stop in the menu bar is not overruled.
    private func again(_ error: Error) {
        let e = error as NSError
        if e.domain == SCStreamErrorDomain, e.code == SCStreamError.Code.userStopped.rawValue { return }
        DispatchQueue.main.async { [weak self] in
            guard let self, self.wanted, self.tries < 6 else { return }
            self.tries += 1
            let wait = min(30.0, pow(2.0, Double(self.tries)))
            NSLog("amux-recorder: verdict=recorder_source_reopening track=system try=%d in_s=%.0f", self.tries, wait)
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + wait) { [weak self] in
                guard let self, self.wanted else { return }
                do { try self.open() } catch { self.again(error) }
                // Stopped while it was opening.
                if !self.wanted { self.stream?.stopCapture { _ in }; self.stream = nil }
            }
        }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        // Only the newest stream is written: a reopened one overlaps the old for a moment.
        guard type == .audio, stream === self.stream, let desc = CMSampleBufferGetFormatDescription(sb),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(desc) else { return }
        var a = asbd.pointee
        guard let fmt = AVAudioFormat(streamDescription: &a) else { return }
        let n = AVAudioFrameCount(CMSampleBufferGetNumSamples(sb))
        guard n > 0, let buf = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: n) else { return }
        buf.frameLength = n
        let st = CMSampleBufferCopyPCMDataIntoAudioBufferList(sb, at: 0, frameCount: Int32(n), into: buf.mutableAudioBufferList)
        let pts = CMSampleBufferGetPresentationTimeStamp(sb)
        let src = pts.isValid ? CMTimeGetSeconds(pts) * 1000 : nil
        if st == noErr {
            if tries > 0 { tries = 0; onBack?() }
            writer.append(buf, arrivedMs: nowMs(), sourceMs: src)
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        guard stream === self.stream else { return }   // one that was replaced
        NSLog("amux-recorder: verdict=recorder_source_failed track=system error=%@", error.localizedDescription)
        writer.expectGap("system_audio_stopped")
        onFailure?(error.localizedDescription)
        again(error)
    }

    func stop() { wanted = false; watch?.cancel(); watch = nil; stream?.stopCapture { _ in }; stream = nil }
}
#endif

// MARK: - The recorder

final class NativeRecorder {
    static let shared = NativeRecorder()
    var state = "idle"           // idle, recording, paused, recovering, failed
    var manifest: RecManifest?
    var dir: URL?
    var writers: [String: TrackWriter] = [:]
    var sources: [RecSource] = []
    var pausedAt: Int64 = 0
    var lastError: String?
    var onChange: (() -> Void)?
    let manifestQueue = DispatchQueue(label: "amux.recorder.manifest")
    var shipping = false
    var shippingVideo = false
    var picture: RecPicture?
    var shipTimer: Timer?
    var sleepObservers: [NSObjectProtocol] = []
    /// The words of the recording in progress, and of one just stopped whose
    /// last words are still settling (amux-livescribe-core.swift).
    var live: LiveTranscript?
    var lastLive: LiveTranscript?
    var onLive: (([String: Any]) -> Void)?

    var isActive: Bool { state == "recording" || state == "paused" }

    /// A picture is being taken, or is about to be.
    var filming: Bool { ["starting", "live", "hidden", "paused"].contains(picture?.status()["state"] as? String ?? "off") }

    static var systemAudioAvailable: Bool {
        #if os(macOS)
        if #available(macOS 13.0, *) { return true }
        #endif
        return false
    }

    // ── manifest ──
    func saveManifest() {
        manifestQueue.sync {
            guard let m = manifest, let d = dir else { return }
            if let data = try? JSONEncoder().encode(m) {
                try? data.write(to: d.appendingPathComponent("manifest.json"), options: .atomic)
            }
        }
    }

    /// Change one recording's manifest, live or spooled, in one step: the sound
    /// and the picture upload side by side and both mark pieces sent.
    @discardableResult
    func mutate(_ id: String, _ d: URL, _ change: (inout RecManifest) -> Void) -> RecManifest? {
        manifestQueue.sync {
            guard var m = manifest?.id == id ? manifest : loadManifest(d) else { return nil }
            change(&m)
            if manifest?.id == id { manifest = m }
            writeManifest(m, d)
            return m
        }
    }

    func status() -> [String: Any] {
        var s: [String: Any] = ["available": true, "state": state, "system_audio_available": NativeRecorder.systemAudioAvailable]
        if let m = manifest {
            let pending = m.segments.filter { !$0.uploaded }.count
            s["id"] = m.id
            s["started_at"] = m.started_at
            s["elapsed_ms"] = (state == "paused" ? pausedAt : nowMs()) - m.started_at - pausedTotal
            s["tracks"] = m.tracks
            s["segments"] = m.segments.count
            s["pending_upload"] = pending
            s["gaps"] = m.gaps.filter { $0.track != recorderVideoTrack }.count   // the sound's
            s["levels"] = writers.mapValues { Double($0.level) }
            var v = picture?.status() ?? ["state": "off"]
            if let e = m.video_error { v["error"] = e }
            s["video"] = v
        }
        s["spooled"] = spooledIDs().count
        #if os(macOS)
        s["inputs"] = recorderInputDevices().map { $0.name }
        s["input"] = recorderChosenInput() ?? ""
        #endif
        if let e = lastError { s["error"] = e }
        return s
    }
    var pausedTotal: Int64 = 0

    func changed() { DispatchQueue.main.async { self.onChange?() } }

    // ── lifecycle ──
    func start(sources wanted: [String]) -> String? {
        guard !isActive else { return "already recording" }
        let id = "n" + String(Int64(Date().timeIntervalSince1970 * 1000), radix: 36) + String(Int.random(in: 0..<1_679_616), radix: 36)
        let d = recorderSpoolRoot().appendingPathComponent(id)
        do { try FileManager.default.createDirectory(at: d, withIntermediateDirectories: true) } catch {
            return "could not create the recording folder: \(error.localizedDescription)"
        }
        let started = nowMs()
        var tracks: [String] = []
        var made: [RecSource] = []
        writers = [:]
        for name in wanted {
            switch name {
            case "mic":
                let w = makeWriter("mic", d, started); made.append(MicSource(writer: w)); tracks.append("mic")
            case "tone", "tone2", "beep", "beep2":
                let t = name.hasSuffix("2") ? "system" : "mic"
                let w = makeWriter(t, d, started); made.append(ToneSource(track: t, writer: w, beeps: name.hasPrefix("beep"))); tracks.append(t)
            case "speech", "speech2":
                let t = name == "speech" ? "mic" : "system"
                let w = makeWriter(t, d, started)
                if let s = SpeechFileSource(track: t, writer: w) { made.append(s); tracks.append(t) }
            case "system":
                #if canImport(ScreenCaptureKit) && os(macOS)
                if #available(macOS 13.0, *) {
                    let w = makeWriter("system", d, started)
                    let s = SystemAudioSource(writer: w)
                    s.onFailure = { [weak self] e in self?.lastError = "system audio: " + e; self?.changed() }
                    s.micAt = { [weak self] in self?.writers["mic"]?.voiceAt ?? 0 }
                    s.onBack = { [weak self] in
                        if self?.lastError?.hasPrefix("system audio: ") == true { self?.lastError = nil; self?.changed() }
                    }
                    made.append(s); tracks.append("system")
                } else { lastError = "system audio needs macOS 13" }
                #else
                lastError = "system audio needs macOS 13"
                #endif
            default: break
            }
        }
        guard !made.isEmpty else { return "no source to record from" }
        dir = d
        manifest = RecManifest(id: id, started_at: started, tz_offset_min: TimeZone.current.secondsFromGMT() / 60,
                               device: recorderDeviceName(), tracks: tracks, state: "recording",
                               segments: [], gaps: [], ended_at: nil, recovered: false, session_open: false, error: nil)
        saveManifest()
        startLive(id, started, d)
        var started_ok: [RecSource] = []
        for s in made {
            do { try s.start(); started_ok.append(s) } catch {
                lastError = "\(s.track): \(error.localizedDescription)"
                NSLog("amux-recorder: verdict=recorder_source_failed track=%@ error=%@", s.track, error.localizedDescription)
            }
        }
        guard !started_ok.isEmpty else {
            try? FileManager.default.removeItem(at: d)
            manifest = nil; dir = nil; writers = [:]; live = nil
            return lastError ?? "no source started"
        }
        sources = started_ok
        // A source that failed to start is not a track of this recording: it
        // said tracks=mic,system while the system track had failed (2026-11-08).
        let live = started_ok.map { $0.track }
        if live.count != tracks.count {
            manifestQueue.sync { manifest?.tracks = live }
            saveManifest()
        }
        state = "recording"
        pausedTotal = 0
        watchSleep()
        NSLog("amux-recorder: verdict=recorder_started id=%@ tracks=%@ asked=%@", id, live.joined(separator: ","), tracks.joined(separator: ","))
        changed()
        ship()   // opens the session now, so the first words have somewhere to go
        return nil
    }

    private func makeWriter(_ track: String, _ d: URL, _ started: Int64) -> TrackWriter {
        let w = TrackWriter(track: track, dir: d, startedAt: started, firstSeq: 0)
        w.onSegment = { [weak self] seg in
            guard let self = self else { return }
            self.manifestQueue.sync { self.manifest?.segments.append(seg) }
            self.saveManifest()
            self.changed()
        }
        w.onGap = { [weak self] g in
            guard let self = self else { return }
            NSLog("amux-recorder: verdict=recorder_gap track=%@ at_ms=%lld dur_ms=%lld why=%@", g.track, g.at_ms, g.dur_ms, g.why)
            self.manifestQueue.sync { self.manifest?.gaps.append(g) }
            self.saveManifest()
            self.changed()
        }
        w.onError = { [weak self] e in self?.lastError = e; self?.changed() }
        writers[track] = w
        return w
    }

    // ── the picture ──

    /// Give the running recording a picture track. `make` gets the folder, the
    /// recording's zero and where to hand each finished piece and gap.
    func attachPicture(_ make: (URL, Int64, @escaping (RecSegment) -> Void, @escaping (RecGap) -> Void) -> RecPicture) -> String? {
        guard isActive, let m = manifest, let d = dir else { return "nothing is recording" }
        guard picture == nil else { return nil }
        let id = m.id
        picture = make(d, m.started_at, { [weak self] seg in
            guard let self = self else { return }
            self.mutate(id, d) { m in
                if !m.tracks.contains(recorderVideoTrack) { m.tracks.append(recorderVideoTrack) }
                m.segments.append(seg)
            }
            self.changed()
        }, { [weak self] g in
            NSLog("amux-recorder: verdict=recorder_gap track=%@ at_ms=%lld dur_ms=%lld why=%@", g.track, g.at_ms, g.dur_ms, g.why)
            self?.mutate(id, d) { $0.gaps.append(g) }
        })
        return nil
    }

    func pause() {
        guard state == "recording" else { return }
        sources.forEach { $0.stop() }   // releases the microphone while paused
        writers.values.forEach { $0.expectGap("paused"); $0.flush() }
        picture?.hold("paused")
        live?.settle()
        pausedAt = nowMs()
        state = "paused"
        manifest?.state = "paused"
        saveManifest()
        changed()
    }

    func resume() {
        guard state == "paused" else { return }
        pausedTotal += nowMs() - pausedAt
        for s in sources { do { try s.start() } catch { lastError = "\(s.track): \(error.localizedDescription)" } }
        picture?.resume()
        state = "recording"
        manifest?.state = "recording"
        saveManifest()
        changed()
    }

    /// Stop capture and finish every segment. Synchronous, so quit and SIGTERM
    /// can call it and know the audio is on disk when it returns.
    func stop() {
        guard isActive, let id = manifest?.id, let d = dir else { return }
        let ended = nowMs()
        sources.forEach { $0.stop() }
        sources = []
        writers.values.forEach { $0.flush() }
        // The sound is whole on disk; the picture gets a moment to close, and
        // whatever it finished by then is what the recording has.
        if let p = picture {
            let closed = DispatchSemaphore(value: 0)
            p.finish { closed.signal() }
            if closed.wait(timeout: .now() + 5) != .success { NSLog("amux-recorder: verdict=recorder_video_slow_stop id=%@ waited_s=5", id) }
            picture = nil
        }
        let m = mutate(id, d) { $0.state = "stopped"; $0.ended_at = ended }
        NSLog("amux-recorder: verdict=recorder_stopped id=%@ segments=%d gaps=%d", id, m?.segments.count ?? 0, m?.gaps.count ?? 0)
        state = "idle"
        manifestQueue.sync { manifest = nil; dir = nil }
        writers = [:]
        stopLive()
        unwatchSleep()
        changed()
        ship()
    }

    // ── sleep and wake (macOS; iOS reports interruptions instead) ──
    func watchSleep() {
        #if os(macOS)
        let nc = NSWorkspace.shared.notificationCenter
        sleepObservers = [
            nc.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { [weak self] _ in
                self?.writers.values.forEach { $0.expectGap("sleep"); $0.flush() }
                self?.picture?.hold("sleep")
            },
            nc.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
                guard let self = self, self.state == "recording" else { return }
                for s in self.sources { (s as? MicSource)?.restart(why: "sleep") }
                self.picture?.resume()
            },
        ]
        #endif
    }

    func unwatchSleep() {
        #if os(macOS)
        sleepObservers.forEach { NSWorkspace.shared.notificationCenter.removeObserver($0) }
        #endif
        sleepObservers = []
    }

    /// iOS: a phone call or Siri took the audio session. The gap is measured
    /// from the buffers around it; the engine restarts when it ends.
    func interrupted(_ began: Bool) {
        guard state == "recording" else { return }
        if began { writers.values.forEach { $0.expectGap("interruption"); $0.flush() } }
        else { for s in sources { (s as? MicSource)?.restart(why: "interruption") } }
    }

    /// Tests: the same handlers a real sleep runs, around a source that goes
    /// quiet for `seconds`.
    func simulateSleep(_ seconds: Double) {
        writers.values.forEach { $0.expectGap("sleep") }
        sources.compactMap { $0 as? ToneSource }.forEach { $0.stall(seconds) }
        picture?.hold("sleep")
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { [weak self] in self?.picture?.resume() }
    }

    // ── recovery ──
    func spooledIDs() -> [String] {
        let root = recorderSpoolRoot()
        let ids = (try? FileManager.default.contentsOfDirectory(atPath: root.path)) ?? []
        return ids.filter { id in id != manifest?.id && FileManager.default.fileExists(atPath: root.appendingPathComponent(id).appendingPathComponent("manifest.json").path) }
    }

    func loadManifest(_ d: URL) -> RecManifest? {
        guard let data = try? Data(contentsOf: d.appendingPathComponent("manifest.json")) else { return nil }
        return try? JSONDecoder().decode(RecManifest.self, from: data)
    }

    func writeManifest(_ m: RecManifest, _ d: URL) {
        if let data = try? JSONEncoder().encode(m) { try? data.write(to: d.appendingPathComponent("manifest.json"), options: .atomic) }
    }

    /// At launch: a recording whose process died is closed with what reached
    /// disk, including the open segment (ADTS decodes up to its last frame).
    func recoverInterrupted() {
        let root = recorderSpoolRoot()
        forgetKeptPictures(root)
        for id in spooledIDs() {
            let d = root.appendingPathComponent(id)
            guard var m = loadManifest(d), m.state == "recording" || m.state == "paused" else { continue }
            var rescued = 0
            let files = (try? FileManager.default.contentsOfDirectory(atPath: d.path)) ?? []
            // A picture's open piece was only in memory; a half-written one is no piece.
            for name in files where name.hasPrefix(".tmp-") && name.hasSuffix(".m4s") { try? FileManager.default.removeItem(at: d.appendingPathComponent(name)) }
            for name in files where name.hasPrefix(".tmp-") && name.hasSuffix(".aac") {
                let parts = name.dropFirst(5).dropLast(4).split(separator: "-")
                guard parts.count == 2, let seq = Int(parts[1]) else { continue }
                let track = String(parts[0])
                let tmp = d.appendingPathComponent(name)
                let final = d.appendingPathComponent(String(format: "%@-%08d.aac", track, seq))
                guard let f = try? AVAudioFile(forReading: tmp), f.length > 0 else {
                    m.gaps.append(RecGap(track: track, at_ms: 0, dur_ms: 0, why: "crash_unreadable_segment"))
                    continue
                }
                let dur = Int64(Double(f.length) / f.processingFormat.sampleRate * 1000)
                let prevEnd = m.segments.filter { $0.track == track }.map { $0.start_ms + $0.dur_ms }.max() ?? m.started_at
                try? FileManager.default.moveItem(at: tmp, to: final)
                let bytes = (try? FileManager.default.attributesOfItem(atPath: final.path)[.size] as? Int64) ?? 0
                m.segments.append(RecSegment(track: track, seq: seq, start_ms: prevEnd, dur_ms: dur, bytes: bytes,
                                             sha256: sha256Hex(final), file: final.lastPathComponent, uploaded: false))
                rescued += 1
            }
            m.state = "stopped"
            m.recovered = true
            m.ended_at = m.segments.map { $0.start_ms + $0.dur_ms }.max() ?? m.started_at
            if let end = m.segments.filter({ $0.track == recorderVideoTrack }).map({ $0.start_ms + $0.dur_ms }).max(), m.ended_at! - end > recorderGapSlackMs {
                m.gaps.append(RecGap(track: recorderVideoTrack, at_ms: end - m.started_at, dur_ms: m.ended_at! - end, why: "crash"))
            }
            writeManifest(m, d)
            NSLog("amux-recorder: verdict=recorder_recovered id=%@ segments=%d rescued_open=%d", id, m.segments.count, rescued)
        }
    }

    // ── upload ──
    func startShipping(host: RecorderHost) {
        shipTimer?.invalidate()
        shipTimer = Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { [weak self] _ in self?.ship() }
        self.host = host
        ship()
    }
    weak var host: RecorderHost?

    func ship() {
        guard !shipping, let host = host, let server = host.recorderServer else { return }
        let root = recorderSpoolRoot()
        var work: [URL] = spooledIDs().map { root.appendingPathComponent($0) }
        if let d = dir { work.insert(d, at: 0) }   // the live recording's finished segments too
        guard !work.isEmpty else { return }
        shipPictures(work, host: host, server: server)
        shipping = true
        host.recorderToken { [weak self] token in
            DispatchQueue.global(qos: .utility).async {
                for d in work { self?.shipOne(d, server: server, token: token) }
                DispatchQueue.main.async { self?.shipping = false; self?.changed() }
            }
        }
    }

    func request(_ server: URL, _ path: String, method: String, token: String?, json: Any? = nil, body: Data? = nil,
                         contentType: String = "application/json", timeout: Double = 60) -> (Int, [String: Any]?) {
        let base = server.absoluteString.hasSuffix("/") ? String(server.absoluteString.dropLast()) : server.absoluteString
        guard let url = URL(string: base + path) else { return (0, nil) }
        var req = URLRequest(url: url)
        req.httpMethod = method
        req.timeoutInterval = timeout
        if let t = token { req.setValue("Bearer " + t, forHTTPHeaderField: "Authorization") }
        req.addWebCookies()
        req.setValue(contentType, forHTTPHeaderField: "Content-Type")
        if let j = json { req.httpBody = try? JSONSerialization.data(withJSONObject: j) } else { req.httpBody = body }
        let done = DispatchSemaphore(value: 0)
        var status = 0
        var obj: [String: Any]?
        let session = URLSession(configuration: .ephemeral, delegate: host?.recorderSessionDelegate(), delegateQueue: nil)
        session.dataTask(with: req) { data, resp, _ in
            status = (resp as? HTTPURLResponse)?.statusCode ?? 0
            obj = data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
            done.signal()
        }.resumeSameHost()
        _ = done.wait(timeout: .now() + timeout * 1.5)
        session.finishTasksAndInvalidate()
        return (status, obj)
    }

    /// Send the sound the server lacks, and finish a stopped recording. Runs
    /// off the main thread; every step is idempotent on the server.
    private func shipOne(_ d: URL, server: URL, token: String?) {
        guard var m = manifestQueue.sync(execute: { d == dir ? manifest : loadManifest(d) }) else { return }
        let id = m.id
        let sound = m.tracks.filter { $0 != recorderVideoTrack }
        if !m.session_open {
            // Never `video` here: an older server takes any name for a sound
            // track and could then file nothing. The picture asks to join.
            let (st, _) = openSession(m, sound, server: server, token: token)
            guard (200..<300).contains(st) else {
                NSLog("amux-recorder: verdict=recorder_ship_failed id=%@ step=open status=%d", id, st)
                return
            }
            mutate(id, d) { $0.session_open = true }
        }
        for s in m.segments where !s.uploaded && s.track != recorderVideoTrack {
            let (st, why) = sendPiece(id, s, d, server: server, token: token, contentType: "audio/aac", timeout: 60)
            guard (200..<300).contains(st) else {
                NSLog("amux-recorder: verdict=recorder_ship_failed id=%@ step=chunk seq=%d status=%d error=%@", id, s.seq, st, why)
                return
            }
        }
        m = manifestQueue.sync { d == dir ? manifest : loadManifest(d) } ?? m
        guard m.state == "stopped", !m.segments.contains(where: { !$0.uploaded && $0.track != recorderVideoTrack }) else { return }
        let picture = m.has(recorderVideoTrack) && m.video_open != false
        // The picture's own lane is still sending, and calls back when done.
        if m.has(recorderVideoTrack), m.video_error == nil, m.segments.contains(where: { !$0.uploaded }) { return }
        guard shipLive(id, d, server: server, token: token) else { return }
        if let next = m.next_finish_at, nowMs() < next { return }
        finish(m, d, picture: picture, server: server, token: token)
    }

    private func openSession(_ m: RecManifest, _ tracks: [String], server: URL, token: String?) -> (Int, [String: Any]?) {
        request(server, "/api/recordings/sessions", method: "POST", token: token, json: [
            "id": m.id, "started_at": m.started_at, "tz_offset_min": m.tz_offset_min, "mime": "audio/aac",
            "device": m.device, "chunk_kind": "segment", "tracks": tracks, "recovered": m.recovered])
    }

    /// Send one piece and mark it sent. A piece whose file is gone is declared
    /// lost: it was skipped, then asked for by every finish, forever.
    private func sendPiece(_ id: String, _ s: RecSegment, _ d: URL, server: URL, token: String?, contentType: String, timeout: Double) -> (Int, String) {
        let same = { (x: RecSegment) in x.track == s.track && x.seq == s.seq }
        guard let data = try? Data(contentsOf: d.appendingPathComponent(s.file)) else {
            NSLog("amux-recorder: verdict=recorder_piece_gone id=%@ track=%@ seq=%d", id, s.track, s.seq)
            mutate(id, d) { m in
                m.gone = m.gone ?? [:]
                m.gone![s.track, default: []].append(s.seq)
                if let i = m.segments.firstIndex(where: same) { m.segments[i].uploaded = true }
            }
            return (200, "")
        }
        let path = "/api/recordings/sessions/\(id)/chunks/\(s.track)/\(s.seq)?sha256=\(s.sha256)&start_ms=\(s.start_ms)&dur_ms=\(s.dur_ms)"
        let (st, obj) = request(server, path, method: "PUT", token: token, body: data, contentType: contentType, timeout: timeout)
        if (200..<300).contains(st) { mutate(id, d) { m in if let i = m.segments.firstIndex(where: same) { m.segments[i].uploaded = true } } }
        return (st, (obj?["error"] as? String) ?? "")
    }

    private func finish(_ m: RecManifest, _ d: URL, picture: Bool, server: URL, token: String?) {
        let id = m.id
        var st = 0
        var obj: [String: Any]?
        // Joining a picture outlasts a request, so the server answered 202 and
        // is asked how it is going, not told to finish again.
        if picture, (m.finish_tries ?? 0) > 0 {
            (st, obj) = request(server, "/api/recordings/sessions/\(id)", method: "GET", token: token)
            if st == 200, (obj?["state"] as? String) == "finishing" { st = 202 }
        }
        if st == 0 || (obj?["state"] as? String) == "open" || st == 404 {
            var last: [String: Int] = [:]
            var lost: [String: [Int]] = [:]
            for t in m.tracks where t != recorderVideoTrack || picture {
                if let mx = m.segments.filter({ $0.track == t }).map({ $0.seq }).max() { last[t] = mx }
                let l = m.lost(t)
                if !l.isEmpty { lost[t] = l }
            }
            let gaps = m.gaps.map { ["track": $0.track, "at_ms": $0.at_ms, "dur_ms": $0.dur_ms, "why": $0.why] as [String: Any] }
            var body: [String: Any] = ["ended_at": m.ended_at ?? nowMs(), "last_seq": last, "lost": lost, "gaps": gaps, "recovered": m.recovered]
            // Why the picture is missing goes with the recording: it can be given
            // up after you stopped, when nothing on this Mac is showing it.
            if let why = m.video_error { body["video_error"] = why + (keptPicture(m).map { " The video is on that Mac for 7 days: " + $0.path } ?? "") }
            (st, obj) = request(server, "/api/recordings/sessions/\(id)/finish", method: "POST", token: token, json: body)
        }
        let state = (obj?["state"] as? String) ?? ""
        if (200..<300).contains(st), state == "finished" {
            NSLog("amux-recorder: verdict=recorder_filed id=%@ file=%@", id, ((obj?["recording"] as? [String: Any])?["file"] as? String) ?? "")
            clearSpool(m, d)
        } else if (200..<300).contains(st), state == "empty" {
            // Nothing was captured, and the server says so on its side too.
            NSLog("amux-recorder: verdict=recorder_empty id=%@ error=%@", id, (obj?["error"] as? String) ?? "")
            clearSpool(m, d)
        } else if st == 202 {
            let n = (m.finish_tries ?? 0) + 1
            mutate(id, d) { $0.finish_tries = n; $0.next_finish_at = nowMs() + Int64(min(300, (picture ? 2 : 5) << min(n, 6))) * 1000 }
            NSLog("amux-recorder: verdict=recorder_finish_pending id=%@ tries=%d error=%@", id, n, (obj?["error"] as? String) ?? "")
        } else if st == 409, let missing = obj?["missing"] as? [String: [Int]] {
            mutate(id, d) { m in
                for (t, seqs) in missing { for i in m.segments.indices where m.segments[i].track == t && seqs.contains(m.segments[i].seq) { m.segments[i].uploaded = false } }
            }
        } else {
            NSLog("amux-recorder: verdict=recorder_ship_failed id=%@ step=finish status=%d state=%@", id, st, state)
        }
    }

    // ── the picture's upload, beside the sound's ──

    private func shipPictures(_ work: [URL], host: RecorderHost, server: URL) {
        guard !shippingVideo else { return }
        let mine = work.filter { d in (d == dir ? manifestQueue.sync { manifest } : loadManifest(d))?.has(recorderVideoTrack) == true }
        guard !mine.isEmpty else { return }
        shippingVideo = true
        host.recorderToken { [weak self] token in
            DispatchQueue.global(qos: .utility).async {
                for d in mine { self?.shipPicture(d, server: server, token: token) }
                DispatchQueue.main.async { self?.shippingVideo = false; self?.changed() }
            }
        }
    }

    private func shipPicture(_ d: URL, server: URL, token: String?) {
        guard let m = manifestQueue.sync(execute: { d == dir ? manifest : loadManifest(d) }), m.session_open, m.video_error == nil,
              m.segments.contains(where: { !$0.uploaded && $0.track == recorderVideoTrack }) else { return }
        if let next = m.video_next_at, nowMs() < next { return }
        if m.video_open != true {
            let (st, obj) = openSession(m, m.tracks.filter { $0 != recorderVideoTrack } + [recorderVideoTrack], server: server, token: token)
            guard (200..<300).contains(st), let tracks = obj?["tracks"] as? [String: Any] else { pictureFailed(m, d, st, "open"); return }
            guard tracks[recorderVideoTrack] != nil else {
                mutate(m.id, d) { $0.video_open = false }
                givePictureUp(m, d, "This amux server is too old to keep a picture, so only the sound is recorded there. Update amux to record video.", reason: "old_server")
                return
            }
            mutate(m.id, d) { $0.video_open = true; $0.video_tries = 0 }
        }
        for s in m.segments where !s.uploaded && s.track == recorderVideoTrack {
            let (st, why) = sendPiece(m.id, s, d, server: server, token: token, contentType: "video/mp4", timeout: 300)
            guard (200..<300).contains(st) else { pictureFailed(m, d, st, "seq \(s.seq) \(why)"); return }
            if (m.video_tries ?? 0) > 0 { mutate(m.id, d) { $0.video_tries = 0; $0.video_next_at = nil } }
        }
        DispatchQueue.main.async { self.ship() }   // a stopped recording was waiting for these
    }

    /// Wait longer each time, and in the end finish without the picture.
    private func pictureFailed(_ m: RecManifest, _ d: URL, _ status: Int, _ why: String) {
        let refused = (400..<500).contains(status) && ![401, 403, 408, 429].contains(status)
        let now = mutate(m.id, d) { m in
            let n = (m.video_tries ?? 0) + 1
            m.video_tries = n
            m.video_next_at = nowMs() + Int64(min(300, 2 << min(n, 8))) * 1000
        }
        let n = now?.video_tries ?? 0
        NSLog("amux-recorder: verdict=recorder_ship_failed id=%@ step=video status=%d tries=%d error=%@", m.id, status, n, why)
        // Failures count against the picture only once the sound is home:
        // while amux is unreachable nothing is sent, and nothing is given up.
        let soundWaits = now?.segments.contains { !$0.uploaded && $0.track != recorderVideoTrack } ?? false
        if n >= (refused ? recorderVideoRefusals : recorderVideoFailures), refused || !soundWaits {
            givePictureUp(m, d, "The picture could not be sent to amux (" + (why.isEmpty ? "HTTP \(status)" : why) + "). The sound is safe.", reason: "refused")
        }
    }

    private func givePictureUp(_ m: RecManifest, _ d: URL, _ words: String, reason: String) {
        NSLog("amux-recorder: verdict=recorder_video_given_up id=%@ reason=%@ error=%@", m.id, reason, words)
        mutate(m.id, d) { $0.video_error = words }
        DispatchQueue.main.async {
            if self.manifest?.id == m.id { self.picture?.hold("not_kept") }
            self.changed()
            self.ship()
        }
    }

    /// Where a picture the server never took is kept, or nil when there is none to keep.
    private func keptPicture(_ m: RecManifest) -> URL? {
        let seqs = m.segments.filter { $0.track == recorderVideoTrack }.map { $0.seq }
        guard m.video_error != nil, seqs.min() == 0, seqs.count > 1 else { return nil }
        return recorderSpoolRoot().appendingPathComponent("kept-\(m.id).mp4")
    }

    /// The recording is filed. A picture the server never took stays on this
    /// device for a week, as one file that plays.
    private func clearSpool(_ m: RecManifest, _ d: URL) {
        let fm = FileManager.default
        let pieces = m.segments.filter { $0.track == recorderVideoTrack }.sorted { $0.seq < $1.seq }
        guard let kept = keptPicture(m) else { try? fm.removeItem(at: d); return }
        fm.createFile(atPath: kept.path, contents: nil)
        if let h = try? FileHandle(forWritingTo: kept) {
            for p in pieces { autoreleasepool { if let data = try? Data(contentsOf: d.appendingPathComponent(p.file)) { h.write(data) } } }
            try? h.close()
        }
        NSLog("amux-recorder: verdict=recorder_video_kept id=%@ path=%@ days=7", m.id, kept.path)
        try? fm.removeItem(at: d)
    }

    private func forgetKeptPictures(_ root: URL) {
        let fm = FileManager.default
        for name in (try? fm.contentsOfDirectory(atPath: root.path)) ?? [] where name.hasPrefix("kept-") && name.hasSuffix(".mp4") {
            let f = root.appendingPathComponent(name)
            if let t = (try? fm.attributesOfItem(atPath: f.path)[.modificationDate]) as? Date, Date().timeIntervalSince(t) > 7 * 86_400 { try? fm.removeItem(at: f) }
        }
    }
}
