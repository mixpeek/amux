import Cocoa
import ScreenCaptureKit
import VideoToolbox
import CoreMedia
import IOKit.pwr_mgt

// Screens on this Mac: one viewer's session (docs/design/screens.md). The
// protocol is the one crates/amux-screens speaks on Linux.
//
//   ScreenCaptureKit  a picture only when something on screen changes, already
//                     scaled to the size the viewer shows
//   VideoToolbox      H.264 on the media engine, in its low-latency mode
//   CGEvent           the viewer's pointer and keys, as this Mac's own
//
// The viewer sets the pace. A picture that does not fit in its window waits in
// `pending`, where the next one replaces it, so what is encoded is always the
// newest and nothing is ever dropped after encoding.
//
// Nothing here knows about the app: desktop/test/screens-host.swift runs it alone.

/// Where a session's messages go. The app gives it a web socket.
protocol ScreensWire: AnyObject {
    func send(text: String)
    func send(data: Data)
    func close()
}

func screensNow() -> Double { CACurrentMediaTime() * 1000 }

/// What the viewer asked for, kept within what the encoder can do.
struct ScreensWish: Equatable {
    var w = 1280, h = 800, fps = 60, kbps = 8000, window = 3

    mutating func take(_ m: [String: Any]) {
        func n(_ k: String, _ lo: Double, _ hi: Double) -> Int? {
            guard let v = (m[k] as? NSNumber)?.doubleValue, v.isFinite, v > 0 else { return nil }
            return Int(min(hi, max(lo, v)))
        }
        w = n("w", 160, 3840) ?? w
        h = n("h", 120, 3840) ?? h
        fps = n("fps", 5, 60) ?? fps
        kbps = n("kbps", 200, 60_000) ?? kbps
        window = n("win", 1, 16) ?? window
    }

    /// The display fitted into what the viewer shows: never enlarged, sides even.
    func fit(_ sw: Int, _ sh: Int) -> (Int, Int) {
        let k = min(Double(w) / Double(max(sw, 2)), Double(h) / Double(max(sh, 2)), 1)
        if k > 0.97 { return (sw & ~1, sh & ~1) }
        func even(_ v: Double) -> Int { max(2, Int((v / 2).rounded()) * 2) }
        return (even(Double(sw) * k), even(Double(sh) * k))
    }
}

/// Kind, flags, encode time, number and capture time, then the picture.
func screensFrame(key: Bool, encodeMs: Double, seq: UInt32, capturedMs: Double, _ body: Data) -> Data {
    var d = Data(capacity: 16 + body.count)
    d.append(1)
    d.append(key ? 1 : 0)
    withUnsafeBytes(of: UInt16(min(65535, max(0, encodeMs * 100))).bigEndian) { d.append(contentsOf: $0) }
    withUnsafeBytes(of: seq.bigEndian) { d.append(contentsOf: $0) }
    withUnsafeBytes(of: capturedMs.bitPattern.bigEndian) { d.append(contentsOf: $0) }
    d.append(body)
    return d
}

// ── H.264 ──

@available(macOS 13.0, *)
final class ScreensEncoder {
    private var session: VTCompressionSession?
    let width: Int, height: Int
    private(set) var kbps = 0
    private(set) var fps = 0
    private var described = Data()
    private var holds = false
    private let out: (Result<Packet?, Error>) -> Void
    struct Packet { let key: Bool; let data: Data; let config: Data?; let captured: Double; let started: Double }
    struct Failure: Error, CustomStringConvertible { let what: String; let status: OSStatus; var description: String { "\(what) (\(status))" } }

    /// `out` runs on VideoToolbox's own thread.
    init(width: Int, height: Int, kbps: Int, fps: Int, out: @escaping (Result<Packet?, Error>) -> Void) throws {
        self.width = width; self.height = height; self.out = out
        func make(_ spec: [CFString: Any]) -> OSStatus {
            VTCompressionSessionCreate(allocator: nil, width: Int32(width), height: Int32(height), codecType: kCMVideoCodecType_H264,
                                       encoderSpecification: spec as CFDictionary, imageBufferAttributes: nil, compressedDataAllocator: nil,
                                       outputCallback: nil, refcon: nil, compressionSessionOut: &session)
        }
        // The low-latency mode gives one picture out for each in and a rate
        // control that holds its rate within a few pictures. Not every size or
        // Mac has it; plain hardware H.264 is next, then whatever there is.
        var st = make([kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true])
        if st != noErr { holds = true; st = make([kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true]) }
        guard st == noErr, let s = session else { throw Failure(what: "no H.264 encoder", status: st) }
        func set(_ k: CFString, _ v: Any) { VTSessionSetProperty(s, key: k, value: v as CFTypeRef) }
        set(kVTCompressionPropertyKey_RealTime, true)
        set(kVTCompressionPropertyKey_AllowFrameReordering, false)
        set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel)
        set(kVTCompressionPropertyKey_MaxKeyFrameInterval, 1_000_000)
        set(kVTCompressionPropertyKey_MaxFrameDelayCount, 0)
        set(kVTCompressionPropertyKey_ColorPrimaries, kCMFormatDescriptionColorPrimaries_ITU_R_709_2)
        set(kVTCompressionPropertyKey_TransferFunction, kCMFormatDescriptionTransferFunction_ITU_R_709_2)
        set(kVTCompressionPropertyKey_YCbCrMatrix, kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2)
        rate(kbps: kbps, fps: fps)
        VTCompressionSessionPrepareToEncodeFrames(s)
    }

    /// Takes effect on the next picture, with no restart.
    func rate(kbps: Int, fps: Int) {
        guard let s = session, kbps != self.kbps || fps != self.fps else { return }
        self.kbps = kbps; self.fps = fps
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_AverageBitRate, value: kbps * 1000 as CFNumber)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: fps as CFNumber)
    }

    func encode(_ image: CVPixelBuffer, captured: Double, key: Bool) throws {
        guard let s = session else { throw Failure(what: "the encoder is closed", status: 0) }
        let started = screensNow()
        let props = key ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        let st = VTCompressionSessionEncodeFrame(s, imageBuffer: image, presentationTimeStamp: CMTime(value: CMTimeValue(started * 1000), timescale: 1_000_000),
                                                 duration: .invalid, frameProperties: props, infoFlagsOut: nil) { [weak self] status, _, buffer in
            self?.encoded(status, buffer, captured, started)
        }
        if st != noErr { throw Failure(what: "the encoder refused a picture", status: st) }
        // The ordinary mode keeps three pictures back until more arrive (measured
        // 2026-12-26); told that no more are coming, it gives this one now.
        if holds { VTCompressionSessionCompleteFrames(s, untilPresentationTimeStamp: .invalid) }
    }

    /// The first encoder in a process waits for macOS to start its encoder
    /// service: 7.4 s on a loaded Mac, against 2 ms for the next. One kept open
    /// while Screens is on means a viewer never meets that.
    private static var warm: ScreensEncoder?
    static func keepWarm(_ on: Bool) {
        DispatchQueue.global(qos: .utility).async {
            let e = on ? try? ScreensEncoder(width: 640, height: 400, kbps: 500, fps: 30, out: { _ in }) : nil
            DispatchQueue.main.async { warm = e }
        }
    }

    private func encoded(_ status: OSStatus, _ buffer: CMSampleBuffer?, _ captured: Double, _ started: Double) {
        guard status == noErr else { out(.failure(Failure(what: "the encoder failed", status: status))); return }
        // The low-latency mode leaves a picture out rather than go over its rate.
        guard let b = buffer, let block = CMSampleBufferGetDataBuffer(b), let format = CMSampleBufferGetFormatDescription(b) else { out(.success(nil)); return }
        let info = (CMSampleBufferGetSampleAttachmentsArray(b, createIfNecessary: false) as? [[CFString: Any]])?.first
        let key = !(info?[kCMSampleAttachmentKey_NotSync] as? Bool ?? false)
        var data = Data(count: CMBlockBufferGetDataLength(block))
        let n = data.count
        let copied = data.withUnsafeMutableBytes { p in p.baseAddress.map { CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: n, destination: $0) } ?? -1 }
        guard copied == noErr else { out(.failure(Failure(what: "a picture could not be read", status: copied))); return }
        var config: Data?
        if key, let atoms = CMFormatDescriptionGetExtension(format, extensionKey: kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms) as? [String: Any],
           let avcc = atoms["avcC"] as? Data, avcc != described {
            described = avcc
            config = avcc
        }
        out(.success(Packet(key: key, data: data, config: config, captured: captured, started: started)))
    }

    func stop() {
        if let s = session { VTCompressionSessionInvalidate(s) }
        session = nil
    }
    deinit { stop() }
}

// ── Pictures ──

struct ScreensDisplay { let id: CGDirectDisplayID; let name: String; let bounds: CGRect; let pw: Int; let ph: Int }

/// A source of pictures: this Mac's screen, or a made-up one for tests.
@available(macOS 13.0, *)
protocol ScreensSource: AnyObject {
    var onPicture: ((CVPixelBuffer, Double) -> Void)? { get set }
    var onEnd: ((String) -> Void)? { get set }
    func start(display: ScreensDisplay, width: Int, height: Int, fps: Int) async throws
    func update(width: Int, height: Int, fps: Int) async throws
    func stop() async
}

@available(macOS 13.0, *)
final class ScreensCapture: NSObject, ScreensSource, SCStreamOutput, SCStreamDelegate {
    var onPicture: ((CVPixelBuffer, Double) -> Void)?
    var onEnd: ((String) -> Void)?
    private var stream: SCStream?
    private let q = DispatchQueue(label: "amux.screens.capture", qos: .userInteractive)

    private func configuration(_ w: Int, _ h: Int, _ fps: Int) -> SCStreamConfiguration {
        let c = SCStreamConfiguration()
        c.width = w; c.height = h
        // A little under the frame time: asking for exactly 1/60 makes a 60 Hz
        // display miss every other refresh when the two clocks drift apart.
        c.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps >= 60 ? 120 : Double(fps) * 1.1))
        c.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        c.colorMatrix = CGDisplayStream.yCbCrMatrix_ITU_R_709_2
        c.colorSpaceName = CGColorSpace.sRGB
        c.showsCursor = false   // the viewer draws it, so it never lags
        c.queueDepth = 6
        c.scalesToFit = true
        return c
    }

    func start(display: ScreensDisplay, width: Int, height: Int, fps: Int) async throws {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        guard let d = content.displays.first(where: { $0.displayID == display.id }) else {
            throw ScreensEncoder.Failure(what: "that display is not connected", status: 0)
        }
        let s = SCStream(filter: SCContentFilter(display: d, excludingWindows: []), configuration: configuration(width, height, fps), delegate: self)
        try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: q)
        try await s.startCapture()
        stream = s
    }
    func update(width: Int, height: Int, fps: Int) async throws { try await stream?.updateConfiguration(configuration(width, height, fps)) }
    func stop() async {
        let s = stream
        stream = nil
        try? await s?.stopCapture()
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer b: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, let image = b.imageBuffer,
              let info = (CMSampleBufferGetSampleAttachmentsArray(b, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]])?.first,
              let raw = info[.status] as? Int, SCFrameStatus(rawValue: raw) == .complete else { return }
        // When the picture reached the display, which is what "now" means to the viewer.
        let shown = (info[.displayTime] as? UInt64).map { CMTimeGetSeconds(CMClockMakeHostTimeFromSystemUnits($0)) * 1000 } ?? screensNow()
        onPicture?(image, min(shown, screensNow()))
    }
    func stream(_ stream: SCStream, didStopWithError error: Error) { onEnd?(error.localizedDescription) }
}

/// A page of moving lines, for tests on a Mac that has granted nothing. The
/// top row is the picture's time in milliseconds, as 24 black or white blocks.
@available(macOS 13.0, *)
final class ScreensTestPicture: ScreensSource {
    var onPicture: ((CVPixelBuffer, Double) -> Void)?
    var onEnd: ((String) -> Void)?
    private var timer: DispatchSourceTimer?
    private var pool: CVPixelBufferPool?
    private var size = (0, 0)
    private let q = DispatchQueue(label: "amux.screens.test", qos: .userInteractive)

    func start(display: ScreensDisplay, width: Int, height: Int, fps: Int) async throws { q.sync { run(width, height, fps) } }
    func update(width: Int, height: Int, fps: Int) async throws { q.sync { run(width, height, fps) } }
    func stop() async { q.sync { timer?.cancel(); timer = nil } }

    private func run(_ w: Int, _ h: Int, _ fps: Int) {
        timer?.cancel()
        size = (w, h)
        CVPixelBufferPoolCreate(nil, nil, [kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelBufferWidthKey: w,
                                           kCVPixelBufferHeightKey: h, kCVPixelBufferIOSurfacePropertiesKey: [:] as [String: Any]] as CFDictionary, &pool)
        let t = DispatchSource.makeTimerSource(flags: .strict, queue: q)
        t.schedule(deadline: .now(), repeating: 1 / Double(fps), leeway: .microseconds(200))
        t.setEventHandler { [weak self] in self?.draw() }
        timer = t
        t.resume()
    }
    private func draw() {
        var made: CVPixelBuffer?
        guard let pool = pool, CVPixelBufferPoolCreatePixelBuffer(nil, pool, &made) == kCVReturnSuccess, let b = made else { return }
        let (w, h) = size, at = screensNow(), ms = UInt32(truncatingIfNeeded: Int(at))
        CVPixelBufferLockBaseAddress(b, [])
        if let y = CVPixelBufferGetBaseAddressOfPlane(b, 0)?.assumingMemoryBound(to: UInt8.self), let c = CVPixelBufferGetBaseAddressOfPlane(b, 1) {
            let row = CVPixelBufferGetBytesPerRowOfPlane(b, 0), scroll = Int(ms / 8)
            memset(c, 128, CVPixelBufferGetBytesPerRowOfPlane(b, 1) * CVPixelBufferGetHeightOfPlane(b, 1))
            for line in 0..<h {
                let p = y + line * row, l = line + scroll
                memset(p, 235, w)
                guard l % 18 < 11 else { continue }
                var x = 24
                while x < w - 3 { if (x / 3 * 7919 + l / 18 * 104_729 + (l % 18) / 3 * 31) % 5 < 2 { p[x] = 40; p[x + 1] = 40; p[x + 2] = 40 }; x += 3 }
            }
            // A film in the middle: every 8 x 8 patch new each time, so there is
            // more to say than any link carries and the rate really decides.
            var x = ms | 1
            for py in stride(from: h / 3, to: h * 2 / 3 - 8, by: 8) { for px in stride(from: w / 3, to: w * 2 / 3 - 8, by: 8) {
                x ^= x << 13; x ^= x >> 17; x ^= x << 5
                for line in 0..<8 { memset(y + (py + line) * row + px, Int32(16 + x % 220), 8) }
            } }
            let block = min(32, max(2, w / 24))
            for line in 0..<min(block, h) { for x in 0..<min(block * 24, w) { (y + line * row)[x] = ms >> UInt32(23 - x / block) & 1 == 1 ? 235 : 16 } }
        }
        CVPixelBufferUnlockBaseAddress(b, [])
        onPicture?(b, at)
    }
}

// ── Keys ──

/// KeyboardEvent.code to this Mac's key codes.
let screensKeyCodes: [String: CGKeyCode] = {
    var m: [String: CGKeyCode] = [
        "Enter": 36, "Tab": 48, "Space": 49, "Backspace": 51, "Escape": 53, "Delete": 117, "Home": 115, "End": 119, "PageUp": 116, "PageDown": 121,
        "ArrowLeft": 123, "ArrowRight": 124, "ArrowDown": 125, "ArrowUp": 126, "MetaLeft": 55, "MetaRight": 54, "ShiftLeft": 56, "ShiftRight": 60,
        "AltLeft": 58, "AltRight": 61, "ControlLeft": 59, "ControlRight": 62, "CapsLock": 57, "Minus": 27, "Equal": 24, "BracketLeft": 33,
        "BracketRight": 30, "Backslash": 42, "Semicolon": 41, "Quote": 39, "Backquote": 50, "Comma": 43, "Period": 47, "Slash": 44,
        "IntlBackslash": 10, "NumpadEnter": 76, "NumpadDecimal": 65, "NumpadMultiply": 67, "NumpadAdd": 69, "NumpadDivide": 75, "NumpadSubtract": 78, "NumpadEqual": 81,
    ]
    for (c, k) in zip("ASDFHGZXCV", [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]) { m["Key\(c)"] = CGKeyCode(k) }
    for (c, k) in zip("BQWERYT", [11, 12, 13, 14, 15, 16, 17]) { m["Key\(c)"] = CGKeyCode(k) }
    for (c, k) in zip("OUIPLJKNM", [31, 32, 34, 35, 37, 38, 40, 45, 46]) { m["Key\(c)"] = CGKeyCode(k) }
    for (i, k) in [29, 18, 19, 20, 21, 23, 22, 26, 28, 25].enumerated() { m["Digit\(i)"] = CGKeyCode(k) }
    for (i, k) in [82, 83, 84, 85, 86, 87, 88, 89, 91, 92].enumerated() { m["Numpad\(i)"] = CGKeyCode(k) }
    for (i, k) in [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111].enumerated() { m["F\(i + 1)"] = CGKeyCode(k) }
    return m
}()

/// The viewer's modifier bits (1 Shift, 2 Control, 4 Option, 8 Command).
func screensFlags(_ bits: Int) -> CGEventFlags {
    var f: CGEventFlags = []
    if bits & 1 != 0 { f.insert(.maskShift) }
    if bits & 2 != 0 { f.insert(.maskControl) }
    if bits & 4 != 0 { f.insert(.maskAlternate) }
    if bits & 8 != 0 { f.insert(.maskCommand) }
    return f
}

/// Posts the viewer's input as this Mac's own.
final class ScreensInput {
    private let source = CGEventSource(stateID: .combinedSessionState)
    /// A test keeps the events instead of posting them.
    var instead: ((CGEvent) -> Void)?
    private var keys: [String: Int] = [:]
    private var buttons = Set<Int>()
    private var last = CGPoint.zero
    var bounds = CGRect.zero

    init() { source?.localEventsSuppressionInterval = 0 }   // the person at the Mac keeps their own mouse

    private func post(_ e: CGEvent?) {
        guard let e = e else { return }
        if let i = instead { i(e) } else { e.post(tap: .cghidEventTap) }
    }
    func point(_ x: Double, _ y: Double) -> CGPoint {
        // A point on the far edge belongs to the next display.
        CGPoint(x: bounds.minX + min(bounds.width - 1, max(0, x * bounds.width)), y: bounds.minY + min(bounds.height - 1, max(0, y * bounds.height)))
    }
    func move(_ x: Double, _ y: Double) {
        let p = point(x, y)
        let kind: CGEventType = buttons.contains(0) ? .leftMouseDragged : buttons.contains(2) ? .rightMouseDragged : buttons.contains(1) ? .otherMouseDragged : .mouseMoved
        let e = CGEvent(mouseEventSource: source, mouseType: kind, mouseCursorPosition: p, mouseButton: buttons.contains(0) ? .left : buttons.contains(2) ? .right : buttons.contains(1) ? .center : .left)
        e?.setIntegerValueField(.mouseEventDeltaX, value: Int64(p.x - last.x))
        e?.setIntegerValueField(.mouseEventDeltaY, value: Int64(p.y - last.y))
        last = p
        post(e)
    }
    func button(_ b: Int, down: Bool, _ x: Double, _ y: Double, clicks: Int, mods: Int) {
        if !down && !buttons.contains(b) { return }
        if down { buttons.insert(b) } else { buttons.remove(b) }
        let kind: CGEventType = b == 0 ? (down ? .leftMouseDown : .leftMouseUp) : b == 2 ? (down ? .rightMouseDown : .rightMouseUp) : (down ? .otherMouseDown : .otherMouseUp)
        let e = CGEvent(mouseEventSource: source, mouseType: kind, mouseCursorPosition: point(x, y), mouseButton: b == 0 ? .left : b == 2 ? .right : .center)
        e?.setIntegerValueField(.mouseEventClickState, value: Int64(max(1, min(3, clicks))))
        e?.flags = screensFlags(mods)
        last = point(x, y)
        post(e)
    }
    /// A trackpad's scroll, phases and all, so lists glide and bounce as they do in person.
    func wheel(_ dx: Double, _ dy: Double, phase: String, mods: Int) {
        func n(_ v: Double) -> Int32 { Int32(max(-4000, min(4000, v.rounded()))) }
        let e = CGEvent(scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2, wheel1: n(-dy), wheel2: n(-dx), wheel3: 0)
        e?.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
        let (p, m): (Int64, Int64) = ["begin": (1, 0), "move": (2, 0), "end": (4, 0), "mbegin": (0, 1), "mmove": (0, 2), "mend": (0, 3)][phase] ?? (0, 0)
        e?.setIntegerValueField(.scrollWheelEventScrollPhase, value: p)
        e?.setIntegerValueField(.scrollWheelEventMomentumPhase, value: m)
        e?.flags = screensFlags(mods)
        post(e)
    }
    func key(_ k: String, code: String, down: Bool, mods: Int) {
        if down { keys[code.isEmpty ? k : code] = mods } else { keys[code.isEmpty ? k : code] = nil }
        let printable = k.count == 1 && mods & (2 | 8) == 0
        guard let kc = screensKeyCodes[code] else {
            if down && printable { text(k) }
            return
        }
        let e = CGEvent(keyboardEventSource: source, virtualKey: kc, keyDown: down)
        // The character the viewer's own layout made, so a French or a Dvorak
        // keyboard types what is printed on it. A shortcut goes by its key.
        if printable {
            let u = Array(k.utf16)
            e?.keyboardSetUnicodeString(stringLength: u.count, unicodeString: u)
            e?.flags = screensFlags(mods & 1)
        } else {
            // macOS marks arrows, Home and F-keys itself, and Mission Control and
            // Spaces answer only to an arrow that carries the mark.
            let own = (e?.flags ?? []).intersection([.maskSecondaryFn, .maskNumericPad])
            e?.flags = screensFlags(mods).union(own)
        }
        post(e)
    }
    func text(_ s: String) {
        for line in s.components(separatedBy: "\n").enumerated() {
            if line.offset > 0 { key("Enter", code: "Enter", down: true, mods: 0); key("Enter", code: "Enter", down: false, mods: 0) }
            var rest = Substring(line.element)
            while !rest.isEmpty {
                let part = rest.prefix(8), u = Array(part.utf16)   // an event carries 20 units at most
                rest = rest.dropFirst(8)
                for down in [true, false] {
                    let e = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: down)
                    e?.flags = []
                    e?.keyboardSetUnicodeString(stringLength: min(20, u.count), unicodeString: u)
                    post(e)
                }
            }
        }
    }
    /// Nothing the viewer pressed stays down once it cannot let go itself.
    func releaseAll() {
        for code in keys.keys { if let kc = screensKeyCodes[code] { let e = CGEvent(keyboardEventSource: source, virtualKey: kc, keyDown: false); e?.flags = []; post(e) } }
        keys = [:]
        for b in buttons {
            let e = CGEvent(mouseEventSource: source, mouseType: b == 0 ? .leftMouseUp : b == 2 ? .rightMouseUp : .otherMouseUp, mouseCursorPosition: last, mouseButton: b == 0 ? .left : b == 2 ? .right : .center)
            post(e)
        }
        buttons = []
    }
}

// ── One viewer ──

@available(macOS 13.0, *)
final class ScreensSession {
    struct Options {
        /// Made-up pictures, and input kept instead of posted.
        var test = false
        var canControl: () -> Bool = { AXIsProcessTrusted() }
        var log: (String) -> Void = { NSLog("%@", $0) }
    }
    private let q = DispatchQueue(label: "amux.screens.session", qos: .userInteractive)
    private weak var wire: ScreensWire?
    private let opts: Options
    private var source: ScreensSource?
    private var encoder: ScreensEncoder?
    let input = ScreensInput()
    private(set) var ended = false
    var onEnd: ((String) -> Void)?

    private var wish = ScreensWish()
    private var running = false
    private var displays: [ScreensDisplay] = []
    private var display: ScreensDisplay?
    private var size = (0, 0)
    private var capturing = false, restarting = false, again = false
    private var pending: (CVPixelBuffer, Double)?
    private var shown: CVPixelBuffer?
    private var polish = 0, polishTimer: DispatchSourceTimer?
    private var seq: UInt32 = 0, acked: UInt32 = 0, inside = 0
    private var forceKey = false
    private var viewOnly = false
    private var failures = 0
    private var movedByViewer = 0.0, pointerWas = CGPoint(x: -1, y: -1)
    private var cursorSeed = -1, cursorIds: [Int: Int] = [:]
    private var clipCount = NSPasteboard.general.changeCount
    private var tickTimer: DispatchSourceTimer?
    private var ticks = 0
    private var stateWas = ""
    private var heard = screensNow()
    private var awake: IOPMAssertionID = 0
    private let began = screensNow()
    private(set) var pictures = 0, inputs = 0

    init(wire: ScreensWire, options: Options = Options()) { self.wire = wire; opts = options }

    private func say(_ m: [String: Any]) {
        guard let d = try? JSONSerialization.data(withJSONObject: m), let s = String(data: d, encoding: .utf8) else { return }
        wire?.send(text: s)
    }

    func start() {
        q.async { [self] in
            // Wakes a sleeping display, and keeps it on while somebody watches. A
            // test must not light the owner's screen.
            if !opts.test {
                var user: IOPMAssertionID = 0
                IOPMAssertionDeclareUserActivity("amux Screens" as CFString, kIOPMUserActiveRemote, &user)
                IOPMAssertionCreateWithName(kIOPMAssertPreventUserIdleDisplaySleep as CFString, IOPMAssertionLevel(kIOPMAssertionLevelOn), "amux Screens" as CFString, &awake)
            }
            readDisplays()
            let t = DispatchSource.makeTimerSource(queue: q)
            t.schedule(deadline: .now(), repeating: 1.0 / 30, leeway: .milliseconds(4))
            t.setEventHandler { [weak self] in self?.tick() }
            tickTimer = t
            t.resume()
        }
    }

    func end(_ why: String) { q.async { self.finish(why) } }
    private func finish(_ why: String) {
        guard !ended else { return }
        ended = true
        input.releaseAll()
        tickTimer?.cancel(); polishTimer?.cancel()
        if awake != 0 { IOPMAssertionRelease(awake) }
        let s = source; source = nil
        s?.onPicture = nil; s?.onEnd = nil
        Task { await s?.stop() }
        encoder?.stop(); encoder = nil
        pending = nil; shown = nil
        opts.log("verdict=screens_session_ended why=\(why) seconds=\(Int((screensNow() - began) / 1000)) pictures=\(pictures) skipped=\(skipped) inputs=\(inputs)")
        wire?.close()
        onEnd?(why)
    }

    // ── Displays ──

    static func allDisplays() -> [ScreensDisplay] {
        var ids = [CGDirectDisplayID](repeating: 0, count: 16), n: UInt32 = 0
        CGGetActiveDisplayList(16, &ids, &n)
        let names = Dictionary(NSScreen.screens.compactMap { s in (s.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber).map { ($0.uint32Value, s.localizedName) } }, uniquingKeysWith: { a, _ in a })
        return ids.prefix(Int(n)).enumerated().map { i, id in
            let mode = CGDisplayCopyDisplayMode(id), b = CGDisplayBounds(id)
            return ScreensDisplay(id: id, name: names[id] ?? "Display \(i + 1)", bounds: b, pw: mode?.pixelWidth ?? Int(b.width), ph: mode?.pixelHeight ?? Int(b.height))
        }
    }
    private func readDisplays() {
        // The screen names come from AppKit, on the main thread.
        let all = opts.test ? [ScreensDisplay(id: 1, name: "Test screen", bounds: CGRect(x: 0, y: 0, width: 1920, height: 1080), pw: 1920, ph: 1080)]
            : DispatchQueue.main.sync { Self.allDisplays() }
        let key = { (d: [ScreensDisplay]) in d.map { "\($0.id) \($0.name) \($0.bounds) \($0.pw)" }.joined(separator: "|") }
        guard key(all) != key(displays) || display == nil else { return }
        displays = all
        let before = display
        display = all.first { $0.id == before?.id } ?? all.first { CGDisplayIsMain($0.id) != 0 } ?? all.first
        input.bounds = display?.bounds ?? .zero
        sayDisplays()
        if running, before.map({ key([$0]) }) != display.map({ key([$0]) }) { restart() }
    }
    private func sayDisplays() {
        say(["t": "displays", "current": "\(display?.id ?? 0)", "displays": displays.map { d -> [String: Any] in
            ["id": "\(d.id)", "name": d.name, "x": Int(d.bounds.minX), "y": Int(d.bounds.minY), "w": Int(d.bounds.width), "h": Int(d.bounds.height), "main": CGDisplayIsMain(d.id) != 0] }])
    }

    // ── Pictures ──

    /// Starts capture again from nothing: another display, or a stream that ended.
    private func restart() {
        guard !restarting else { again = true; return }
        guard let d = display, !ended else { return }
        restarting = true; again = false
        let old = source
        old?.onPicture = nil; old?.onEnd = nil
        let s: ScreensSource = opts.test ? ScreensTestPicture() : ScreensCapture()
        source = s
        size = wish.fit(d.pw, d.ph)
        encoder?.stop(); encoder = nil; pending = nil; shown = nil; inside = 0; forceKey = true
        s.onPicture = { [weak self] b, at in self?.q.async { self?.arrived(b, at) } }
        s.onEnd = { [weak self] why in self?.q.async { self?.stopped(why) } }
        let (w, h) = size, fps = wish.fps
        Task { [weak self] in
            await old?.stop()
            var failed: String?
            do { try await s.start(display: d, width: w, height: h, fps: fps) } catch { failed = error.localizedDescription }
            self?.q.async { [weak self] in
                guard let self = self else { return }
                self.restarting = false
                if self.ended || self.source !== s {
                    Task { await s.stop() }
                    if !self.ended && self.running { self.restart() }
                    return
                }
                if let why = failed { self.stopped(why); return }
                self.capturing = true
                if self.again { self.restart() } else { self.resize() }
            }
        }
    }

    /// A stream ends when displays change, the Mac locks or sleeps, or the owner
    /// takes the permission back. It is tried again a few times, then told.
    private func stopped(_ why: String) {
        guard !ended else { return }
        capturing = false
        failures += 1
        opts.log("verdict=screens_capture_stopped failures=\(failures) why=\(why)")
        if failures > 5 { say(["t": "error", "code": "capture_failed", "error": "This Mac stopped showing its screen: \(why)"]); finish("capture failed"); return }
        q.asyncAfter(deadline: .now() + 0.3 * Double(failures)) { [weak self] in self?.restart() }
    }

    /// The viewer changed size or pace: the same stream, told what it needs now.
    private func resize() {
        guard let d = display, let s = source, capturing, !restarting else { return }
        let want = wish.fit(d.pw, d.ph), fps = wish.fps
        guard want != size || fps != captureFps else { return }
        size = want; captureFps = fps
        Task { [weak self] in
            do { try await s.update(width: want.0, height: want.1, fps: fps) }
            catch { self?.q.async { self?.stopped(error.localizedDescription) } }
        }
    }
    private var captureFps = 0

    private func arrived(_ b: CVPixelBuffer, _ at: Double) {
        guard !ended else { return }
        failures = 0
        pending = (b, at); polish = 4
        feed()
    }

    private func feed() {
        guard running, !ended, inside + Int(seq &- acked) < wish.window else { return }
        let picture: CVPixelBuffer, at: Double
        if let p = pending { (picture, at) = p } else if forceKey, let s = shown { (picture, at) = (s, screensNow()) } else { return }
        // The picture waits in `pending`, where a newer one may replace it.
        guard encoderReady(CVPixelBufferGetWidth(picture), CVPixelBufferGetHeight(picture)) else { pending = (picture, at); return }
        pending = nil; shown = picture
        give(picture, at)
        settle()
    }

    /// True when the encoder fits. Else one is made off this queue, which also
    /// carries the viewer's input: a slow start must not freeze the pointer.
    private func encoderReady(_ w: Int, _ h: Int) -> Bool {
        if let e = encoder, e.width == w, e.height == h { return true }
        guard !making else { return false }
        making = true
        made += 1
        let kbps = wish.kbps, fps = wish.fps, number = made
        DispatchQueue.global(qos: .userInteractive).async { [weak self] in
            let started = screensNow()
            var mine: ScreensEncoder?
            var why = ""
            do { mine = try ScreensEncoder(width: w, height: h, kbps: kbps, fps: fps) { r in self?.q.async { self?.encoded(r, generation: number) } } } catch { why = "\(error)" }
            self?.q.async { [weak self] in
                guard let self = self else { return }
                self.making = false
                guard !self.ended else { mine?.stop(); return }
                let ms = Int(screensNow() - started)
                if ms > 500 { self.opts.log("verdict=screens_encoder_slow_start ms=\(ms)") }
                guard let e = mine else { self.encoderFailed(why); return }
                self.encoder?.stop()
                self.encoder = e; self.using = number; self.inside = 0; self.forceKey = true
                self.feed()
            }
        }
        return false
    }
    private var making = false
    /// A whole picture was asked for and has not come out yet.
    private var sentKeyless = false
    private(set) var skipped = 0
    /// Which encoder a packet came from, and which one is in use.
    private var made = 0, using = 0

    private func give(_ picture: CVPixelBuffer, _ at: Double) {
        guard let e = encoder else { return }
        do {
            e.rate(kbps: wish.kbps, fps: wish.fps)
            inside += 1
            if forceKey { sentKeyless = true }
            try e.encode(picture, captured: at, key: forceKey)
            forceKey = false
        } catch { inside = max(0, inside - 1); encoderFailed("\(error)") }
    }

    private func encoded(_ r: Result<ScreensEncoder.Packet?, Error>, generation: Int) {
        guard !ended, encoder != nil, generation == using else { return }   // the last words of a replaced one
        inside = max(0, inside - 1)
        switch r {
        case .failure(let e): encoderFailed("\(e)")
        case .success(nil):
            skipped += 1
            // Nothing newer may come, so this one is owed to the viewer.
            if pictures == 0 || sentKeyless { forceKey = true }
            polish = max(polish, 2)
            if pending == nil { settle() } else { feed() }
        case .success(let p?):
            sentKeyless = false
            if let c = p.config, let e = encoder {
                say(["t": "config", "codec": String(format: "avc1.%02x%02x%02x", c[c.startIndex + 1], c[c.startIndex + 2], c[c.startIndex + 3]),
                     "desc": c.base64EncodedString(), "w": e.width, "h": e.height])
            }
            seq &+= 1; pictures += 1
            wire?.send(data: screensFrame(key: p.key, encodeMs: screensNow() - p.started, seq: seq, capturedMs: p.captured, p.data))
            feed()
        }
    }
    private func encoderFailed(_ why: String) {
        failures += 1
        opts.log("verdict=screens_encoder_failed failures=\(failures) why=\(why)")
        encoder?.stop(); encoder = nil; forceKey = true
        if failures > 5 { say(["t": "error", "code": "capture_failed", "error": why]); finish("encoder failed") }
    }

    /// The screen went still. The last picture was made to fit the rate, so it is
    /// sent a few times more: each pass spends the idle rate on sharper text.
    private func settle() {
        polishTimer?.cancel()
        guard polish > 0 else { return }
        let t = DispatchSource.makeTimerSource(queue: q)
        t.schedule(deadline: .now() + 0.09)
        t.setEventHandler { [weak self] in
            guard let self = self, self.running, self.pending == nil, self.encoder != nil, let s = self.shown, self.inside + Int(self.seq &- self.acked) < self.wish.window else { return }
            self.polish -= 1
            self.give(s, screensNow())
            self.settle()
        }
        polishTimer = t
        t.resume()
    }

    // ── Pointer, clipboard, lock: looked at 30 times a second ──

    private func tick() {
        guard !ended else { return }
        ticks += 1
        if screensNow() - heard > 12_000 { finish("the viewer went silent"); return }
        if ticks % 60 == 0 { readDisplays() }
        if ticks % 15 == 1 { state(); clipboard() }
        guard !opts.test, running else { return }
        cursor()
        let at = CGEvent(source: nil)?.location ?? .zero
        if at != pointerWas {
            pointerWas = at
            // The viewer draws its own pointer and is told only of moves it did not make.
            if screensNow() - movedByViewer > 250, input.bounds.contains(at) {
                say(["t": "pos", "x": (at.x - input.bounds.minX) / input.bounds.width, "y": (at.y - input.bounds.minY) / input.bounds.height])
            }
        }
    }

    private func state() {
        let locked = (CGSessionCopyCurrentDictionary() as? [String: Any])?["CGSSessionScreenIsLocked"] as? Bool ?? false
        let control = opts.test || opts.canControl()
        let key = "\(locked) \(control)"
        guard key != stateWas else { return }
        stateWas = key
        var m: [String: Any] = ["t": "state", "locked": locked, "control": control]
        if !control { m["why"] = "You can watch. To control this Mac, allow Amux under Accessibility in its System Settings." }
        say(m)
    }

    /// WindowServer counts pointer changes; asking for the number is cheap, and
    /// the picture is read only when it moves.
    private static let seed: (@convention(c) () -> Int32)? = {
        guard let p = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "CGSCurrentCursorSeed") else { return nil }
        return unsafeBitCast(p, to: (@convention(c) () -> Int32).self)
    }()
    private func cursor() {
        let seed = Self.seed.map { Int($0()) } ?? ticks / 6
        guard seed != cursorSeed else { return }
        cursorSeed = seed
        DispatchQueue.main.async { [weak self] in
            guard let c = NSCursor.currentSystem else { return }
            let size = c.image.size, hot = c.hotSpot
            // Twice the points: sharp on a phone and on a Retina display.
            guard size.width > 0, size.width <= 128, size.height <= 128,
                  let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size.width * 2), pixelsHigh: Int(size.height * 2), bitsPerSample: 8, samplesPerPixel: 4,
                                             hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0) else { return }
            rep.size = size
            NSGraphicsContext.saveGraphicsState()
            NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
            c.image.draw(in: CGRect(origin: .zero, size: size))
            NSGraphicsContext.restoreGraphicsState()
            guard let png = rep.representation(using: .png, properties: [:]) else { return }
            self?.q.async { self?.sayCursor(png, size, hot) }
        }
    }
    private func sayCursor(_ png: Data, _ size: CGSize, _ hot: CGPoint) {
        let hash = png.hashValue
        if let id = cursorIds[hash] { say(["t": "cursor", "id": id]); return }
        let id = cursorIds.count + 1
        cursorIds[hash] = id
        say(["t": "cursor", "id": id, "png": png.base64EncodedString(), "w": size.width * 2, "h": size.height * 2, "hx": hot.x * 2, "hy": hot.y * 2, "scale": 2])
    }

    /// Text copied here goes to the viewer, except what a password manager marked private.
    private func clipboard() {
        guard !opts.test else { return }
        let p = NSPasteboard.general
        guard p.changeCount != clipCount else { return }
        clipCount = p.changeCount
        let kinds = Set((p.types ?? []).map(\.rawValue))
        guard kinds.isDisjoint(with: ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType", "com.agilebits.onepassword"]),
              running, let s = p.string(forType: .string), !s.isEmpty, s.utf8.count <= 200_000 else { return }
        say(["t": "clip", "text": s])
    }

    // ── What the viewer says ──

    func received(_ text: String) {
        q.async { [self] in
            guard !ended, let m = (try? JSONSerialization.jsonObject(with: Data(text.utf8))) as? [String: Any], let t = m["t"] as? String else { return }
            heard = screensNow()
            take(t, m)
        }
    }

    private func take(_ t: String, _ m: [String: Any]) {
        func n(_ k: String) -> Double { (m[k] as? NSNumber)?.doubleValue ?? 0 }
        let mods = Int(n("m")), down = n("d") == 1
        switch t {
        case "ack":
            let a = UInt32(max(0, min(Double(UInt32.max), n("seq"))))
            if a > acked, a <= seq { acked = a }
            feed()
        case "ping": say(["t": "pong", "at": n("at"), "host": screensNow()])
        case "start":
            wish.take(m)
            viewOnly = m["view_only"] as? Bool ?? viewOnly
            running = true; acked = seq; forceKey = true; stateWas = ""; cursorSeed = -1; cursorIds = [:]
            if source == nil { restart() } else { resize(); feed() }   // a restart under way starts over by itself
        case "rate": wish.take(m); resize(); feed()
        case "pause":
            // Nobody is looking, so nothing is captured; "start" begins again.
            running = false
            input.releaseAll()
            let s = source
            source = nil; capturing = false; pending = nil
            s?.onPicture = nil; s?.onEnd = nil
            Task { await s?.stop() }
        case "key": forceKey = true; feed()
        case "view_only": input.releaseAll(); viewOnly = m["on"] as? Bool ?? true
        case "release": input.releaseAll()
        case "display":
            guard let id = m["id"] as? String, id != "\(display?.id ?? 0)" else { return }
            guard let d = displays.first(where: { "\($0.id)" == id }) else { say(["t": "note", "note": "That display is not connected any more"]); return }
            input.releaseAll()
            display = d; input.bounds = d.bounds
            sayDisplays(); restart()
        case "clip":
            guard !viewOnly, !opts.test, let s = m["text"] as? String, s.utf8.count <= 200_000 else { return }
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(s, forType: .string)
            clipCount = NSPasteboard.general.changeCount   // it came from there
        default: act(t, m, mods, down, n)
        }
    }

    private func act(_ t: String, _ m: [String: Any], _ mods: Int, _ down: Bool, _ n: (String) -> Double) {
        guard !viewOnly else { return }
        if t != "m" { inputs += 1 }
        switch t {
        case "m": movedByViewer = screensNow(); input.move(n("x"), n("y"))
        case "b": movedByViewer = screensNow(); input.button(Int(n("b")), down: down, n("x"), n("y"), clicks: Int(n("n")), mods: mods)
        case "w": input.wheel(n("dx"), n("dy"), phase: m["p"] as? String ?? "", mods: mods)
        case "k": input.key(m["k"] as? String ?? "", code: m["c"] as? String ?? "", down: down, mods: mods)
        case "text": input.text(String((m["s"] as? String ?? "").prefix(4000)))
        default: break
        }
    }
}
