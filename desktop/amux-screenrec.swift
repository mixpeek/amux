// The Mac app's side of screen recording (amux-screenrec-core.swift): the
// page bridge (the Record tab posts `screen_*` ops on `amuxRecorder`), the
// menu bar items, the region picker and the test hook.
//
// Nothing here draws on screen while a recording runs unless the owner asks
// for the camera bubble. The region picker is shown only BEFORE a recording
// starts, is excluded from capture (sharingType = .none, and amux's windows
// are filtered out of the picture), and closes before the first frame. While
// recording, the only controls are the Record tab and the amux menu bar item
// that is always there.
//
// The camera bubble (Record tab setting "Show my camera in a bubble", off by
// default; Athena's screen-recording-camera): a round window in the corner of
// what is recorded, showing the Mac's camera. It is IN the picture on purpose,
// so it is the one amux window the filter keeps (ScreenRecOptions.cameraWindowID).
// The camera runs only while a recording runs: the bubble opens at start and
// closes, with its capture session, the moment the recording stops or fails.
// A one-window recording has no bubble. Verdicts: camera_bubble_shown,
// camera_bubble_closed, camera_bubble_denied, camera_bubble_no_camera,
// camera_bubble_skipped.

import Cocoa
import ScreenCaptureKit
import AVFoundation

extension AppDelegate {
    func setUpScreenRecorder() {
        guard #available(macOS 13.0, *) else { return }
        let r = ScreenRecorder.shared
        r.host = self
        r.onChange = { [weak self] in
            // The camera is on only while a recording runs.
            if CameraBubble.shared.live && !r.isActive && !NativeRecorder.shared.isActive { CameraBubble.shared.close(why: r.lastError == nil ? "stopped" : "failed") }
            self?.pushScreenRecStatus()
            GlobalDictation.shared.bar?.recordingChanged()
        }
        r.startShipping()
    }

    /// `screen_sources`, `screen_start`, `screen_stop`, `screen_status` from the Record tab.
    func screenRecMessage(_ d: [String: Any], from c: DashboardWindowController) {
        guard #available(macOS 13.0, *) else {
            pushScreenRecStatus(["available": false, "error": "screen recording needs macOS 13 or later"], to: [c]); return
        }
        let r = ScreenRecorder.shared
        switch d["op"] as? String ?? "" {
        case "screen_sources":
            ScreenRecorder.sources { list in
                DispatchQueue.main.async { self.evalJSON("window._nativeScreenSources", list, in: [c]) }
            }
            return
        case "screen_start":
            // While the recorder runs, its recording gets the picture: one
            // meeting is one recording, never two side by side.
            if NativeRecorder.shared.isActive { addPicture(d); pushRecorderStatus(to: [c]); return }
            var o = screenOptions(d)
            let camera = d["camera"] as? Bool ?? false
            let go: (ScreenRecOptions) -> Void = { o in
                guard camera else { r.start(o) { _ in }; return }
                CameraBubble.shared.open(for: o) { wid in
                    var o = o
                    o.cameraWindowID = wid
                    CameraBubble.shared.live = wid != nil
                    r.start(o) { e in if e != nil { CameraBubble.shared.close(why: "start_failed") } }
                }
            }
            if o.mode == "region", o.rect == nil {
                pickRegion { picked in
                    guard let (display, rect) = picked else { NSLog("amux-screenrec: verdict=screen_region_cancelled"); return }
                    o.displayID = display; o.rect = rect
                    go(o)
                }
            } else {
                go(o)
            }
        case "screen_stop":
            if !r.isActive, NativeRecorder.shared.isActive { NativeRecorder.shared.dropVideo() } else { r.stop() }
        default: break
        }
        pushScreenRecStatus(to: [c])
    }

    func screenOptions(_ d: [String: Any]) -> ScreenRecOptions {
        var o = ScreenRecOptions()
        o.mode = (d["mode"] as? String).flatMap { ["display", "window", "region"].contains($0) ? $0 : nil } ?? "display"
        o.displayID = (d["display"] as? NSNumber)?.uint32Value
        o.windowID = (d["window"] as? NSNumber)?.uint32Value
        o.system = d["system"] as? Bool ?? true
        o.mic = d["mic"] as? Bool ?? true
        o.includeAmux = d["include_amux"] as? Bool ?? false
        if let rr = d["rect"] as? [String: Any], let x = rr["x"] as? Double, let y = rr["y"] as? Double,
           let w = rr["w"] as? Double, let h = rr["h"] as? Double {
            o.rect = CGRect(x: x, y: y, width: w, height: h)
        }
        return o
    }

    /// Film `d`'s display, window or region into the recording that is
    /// running, or move its picture there. The camera bubble only when asked: a call shows the
    /// person already.
    func addPicture(_ d: [String: Any]) {
        guard #available(macOS 13.0, *) else { NativeRecorder.shared.lastError = "recording the screen needs macOS 13"; return }
        var o = screenOptions(d)
        o.fps = 15
        let film: (ScreenRecOptions) -> Void = { o in
            // A test copy films a drawn clock, never the owner's screen.
            if let e = NativeRecorder.shared.addVideo(o, source: desktopTestMode ? StandInPicture() : nil) {
                NativeRecorder.shared.lastError = e
                NSLog("amux-desktop: verdict=recorder_video_refused error=%@", e)
                CameraBubble.shared.close(why: "start_failed")
            }
            self.recorderChanged()
        }
        let camera = d["camera"] as? Bool ?? false
        let go: (ScreenRecOptions) -> Void = { o in
            guard camera, !desktopTestMode else { film(o); return }
            CameraBubble.shared.open(for: o) { wid in
                var o = o
                o.cameraWindowID = wid
                CameraBubble.shared.live = wid != nil
                film(o)
            }
        }
        guard o.mode == "region", o.rect == nil else { go(o); return }
        pickRegion { picked in
            guard let (display, rect) = picked else { NSLog("amux-screenrec: verdict=screen_region_cancelled"); return }
            o.displayID = display; o.rect = rect
            go(o)
        }
    }

    func pushScreenRecStatus(_ st: [String: Any]? = nil, to cs: [DashboardWindowController]? = nil) {
        var s = st ?? [:]
        if st == nil, #available(macOS 13.0, *) { s = ScreenRecorder.shared.status() }
        evalJSON("window._nativeScreenRecStatus", s, in: cs ?? controllers)
    }

    func evalJSON(_ fn: String, _ obj: [String: Any], in cs: [DashboardWindowController]) {
        guard let data = try? JSONSerialization.data(withJSONObject: obj), let json = String(data: data, encoding: .utf8) else { return }
        for c in cs where c.webView.url.map(isServerURL) ?? false {
            c.webView.evaluateJavaScript("\(fn) && \(fn)(\(json)); 0", completionHandler: nil)
        }
    }

    // ── menu bar ──

    @objc func recordWholeScreen(_ sender: Any?) {
        guard #available(macOS 13.0, *) else { return }
        if NativeRecorder.shared.isActive { addPicture(["mode": "display"]); return }
        startWithPicture(["mode": "display"], sources: recorderSources)
    }
    @objc func recordScreenRegion(_ sender: Any?) {
        guard #available(macOS 13.0, *) else { return }
        if NativeRecorder.shared.isActive { addPicture(["mode": "region"]); return }
        startWithPicture(["mode": "region"], sources: recorderSources)
    }
    @objc func dropPicture(_ sender: Any?) {
        if #available(macOS 13.0, *) { NativeRecorder.shared.dropVideo() }
    }
    @objc func stopScreenRecording(_ sender: Any?) {
        guard #available(macOS 13.0, *) else { return }
        ScreenRecorder.shared.stop()
    }

    /// The status menu's screen items: what to start, or the running one's stop.
    func addScreenRecItems(_ add: (String, Selector) -> NSMenuItem) {
        guard #available(macOS 13.0, *) else { return }
        let r = ScreenRecorder.shared
        if r.isActive || r.state == "finishing" {
            let ms = (r.status()["elapsed_ms"] as? Int64) ?? 0
            let t = ms / 1000
            add(String(format: "Stop Screen Recording (%d:%02d)", t / 60, t % 60), #selector(stopScreenRecording(_:))).target = self
        } else if NativeRecorder.shared.filming {
            add("Stop Filming the Screen", #selector(dropPicture(_:))).target = self
        } else if NativeRecorder.shared.isActive {
            add("Add Entire Screen to This Recording", #selector(recordWholeScreen(_:))).target = self
            add("Add Selected Portion to This Recording…", #selector(recordScreenRegion(_:))).target = self
        } else {
            add("Record Entire Screen", #selector(recordWholeScreen(_:))).target = self
            add("Record Selected Portion…", #selector(recordScreenRegion(_:))).target = self
            add("Record a Window…", #selector(openRecordTab(_:))).target = self
        }
    }

    // ── region picker ──

    /// A dimmed layer over the screen under the pointer: drag a rectangle,
    /// Return or a mouse-up starts, Escape cancels. It is excluded from every
    /// capture and is gone before recording starts.
    func pickRegion(_ done: @escaping ((UInt32, CGRect)?) -> Void) {
        let screen = NSScreen.screens.first { NSMouseInRect(NSEvent.mouseLocation, $0.frame, false) } ?? NSScreen.main
        guard let s = screen, let num = s.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber else { done(nil); return }
        let w = RegionPickerWindow(contentRect: s.frame, styleMask: .borderless, backing: .buffered, defer: false)
        w.level = .screenSaver
        w.isOpaque = false
        w.backgroundColor = .clear
        w.sharingType = .none
        w.ignoresMouseEvents = false
        w.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        let v = RegionPickerView(frame: NSRect(origin: .zero, size: s.frame.size))
        v.onDone = { [weak w] rect in
            w?.orderOut(nil)
            regionPicker = nil
            guard let r = rect else { done(nil); return }
            // View points (bottom-left origin) to display points (top-left origin).
            let top = CGRect(x: r.minX, y: s.frame.height - r.maxY, width: r.width, height: r.height)
            // One runloop turn so the layer is gone before the first frame.
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { done((num.uint32Value, top)) }
        }
        w.contentView = v
        regionPicker = w
        NSApp.activate(ignoringOtherApps: true)
        w.makeKeyAndOrderFront(nil)
        w.makeFirstResponder(v)
        NSCursor.crosshair.push()
    }

    /// amux://test/screenrec?op=start&mode=display|window|region&window=ID&rect=x,y,w,h&mic=0&system=1|stop|sources
    /// writes the status to <state file>.screenrec.json.
    func screenRecTestHook(_ q: [URLQueryItem]) {
        guard #available(macOS 13.0, *) else { return }
        let r = ScreenRecorder.shared
        let v = { (k: String) in q.first { $0.name == k }?.value ?? "" }
        let write: ([String: Any]) -> Void = { extra in
            guard let path = ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_STATE"] else { return }
            var st = r.status()
            st["spool"] = screenRecSpoolRoot().path
            for (k, x) in extra { st[k] = x }
            if let data = try? JSONSerialization.data(withJSONObject: st, options: [.sortedKeys]) {
                try? data.write(to: URL(fileURLWithPath: path + ".screenrec.json"), options: .atomic)
            }
        }
        switch v("op") {
        case "start":
            var o = ScreenRecOptions(mode: v("mode").isEmpty ? "display" : v("mode"))
            o.windowID = UInt32(v("window"))
            o.mic = v("mic") != "0"
            o.system = v("system") != "0"
            let p = v("rect").split(separator: ",").compactMap { Double($0) }
            if p.count == 4 { o.rect = CGRect(x: p[0], y: p[1], width: p[2], height: p[3]) }
            r.start(o) { e in write(["start_error": e ?? ""]) }
        case "stop": r.stop { f in write(["stopped_file": f?.path ?? ""]) }
        case "ship": r.ship { write([:]) }
        case "sources": ScreenRecorder.sources { list in DispatchQueue.main.async { write(["sources": list]) } }
        // The bubble alone, with a still stand-in for the camera: no recording
        // and no camera, so a test never films the room or the screen.
        // ?mode=display|region|window&rect=x,y,w,h opens it; op=bubble_close closes it.
        case "bubble":
            var o = ScreenRecOptions(mode: v("mode").isEmpty ? "display" : v("mode"))
            let p = v("rect").split(separator: ",").compactMap { Double($0) }
            if p.count == 4 { o.rect = CGRect(x: p[0], y: p[1], width: p[2], height: p[3]) }
            CameraBubble.shared.open(for: o, standIn: true) { wid in write(["bubble": CameraBubble.shared.state, "bubble_window": wid.map { Int($0) } ?? 0]) }
        case "bubble_close":
            CameraBubble.shared.close(why: "test")
            write(["bubble": CameraBubble.shared.state])
        default: write([:])
        }
    }
}

var regionPicker: NSWindow?

final class RegionPickerWindow: NSWindow {
    override var canBecomeKey: Bool { true }
}

final class RegionPickerView: NSView {
    var start: NSPoint?
    var rect: NSRect?
    var onDone: ((NSRect?) -> Void)?
    override var acceptsFirstResponder: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.black.withAlphaComponent(0.3).setFill()
        bounds.fill()
        guard let r = rect else {
            let s = "Drag to choose what to record. Esc cancels." as NSString
            let a: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 15, weight: .medium), .foregroundColor: NSColor.white]
            let sz = s.size(withAttributes: a)
            s.draw(at: NSPoint(x: bounds.midX - sz.width / 2, y: bounds.midY - sz.height / 2), withAttributes: a)
            return
        }
        NSColor.clear.setFill()
        r.fill(using: .copy)
        NSColor.white.setStroke()
        let p = NSBezierPath(rect: r.insetBy(dx: -0.5, dy: -0.5))
        p.lineWidth = 1
        p.setLineDash([5, 3], count: 2, phase: 0)
        p.stroke()
        let label = "\(Int(r.width)) × \(Int(r.height))" as NSString
        label.draw(at: NSPoint(x: r.minX + 4, y: r.minY - 18), withAttributes: [.font: NSFont.monospacedDigitSystemFont(ofSize: 11, weight: .regular), .foregroundColor: NSColor.white])
    }

    override func mouseDown(with e: NSEvent) { start = convert(e.locationInWindow, from: nil); rect = nil; needsDisplay = true }
    override func mouseDragged(with e: NSEvent) {
        guard let s = start else { return }
        let p = convert(e.locationInWindow, from: nil)
        rect = NSRect(x: min(s.x, p.x), y: min(s.y, p.y), width: abs(p.x - s.x), height: abs(p.y - s.y))
        needsDisplay = true
    }
    override func mouseUp(with e: NSEvent) {
        guard let r = rect, r.width >= 16, r.height >= 16 else { rect = nil; needsDisplay = true; return }
        finish(r)
    }
    override func keyDown(with e: NSEvent) {
        if e.keyCode == 53 { finish(nil) }                       // Escape
        else if e.keyCode == 36, let r = rect { finish(r) }      // Return
    }
    func finish(_ r: NSRect?) { NSCursor.pop(); onDone?(r) }
}

// MARK: - Camera bubble

/// The round camera window a screen recording can show (see the header).
final class CameraBubble {
    static let shared = CameraBubble()
    static let size: CGFloat = 180
    private var panel: NSPanel?
    private var session: AVCaptureSession?
    private(set) var standIn = false
    /// Set when a recording starts with the bubble: its end closes the bubble.
    var live = false

    var state: [String: Any] {
        guard let p = panel else { return ["open": false, "camera_running": session?.isRunning ?? false] }
        return ["open": p.isVisible, "frame": NSStringFromRect(p.frame), "capturable": p.sharingType != .none,
                "round": (p.contentView?.layer?.cornerRadius ?? 0) >= CameraBubble.size / 2 - 1,
                "camera_running": session?.isRunning ?? false, "stand_in": standIn]
    }

    /// Opens the bubble for a recording about to start; `done` gets its window
    /// number, or nil when there is no bubble (the recording starts either way).
    func open(for o: ScreenRecOptions, standIn: Bool = false, _ done: @escaping (UInt32?) -> Void) {
        close(why: "reopened")
        guard o.mode != "window" else {
            NSLog("amux-screenrec: verdict=camera_bubble_skipped reason=window_mode")
            done(nil); return
        }
        self.standIn = standIn
        if standIn { show(o, layer: nil); done(panel.map { UInt32($0.windowNumber) }); return }
        let start = { [weak self] in
            guard let self = self else { done(nil); return }
            guard let dev = AVCaptureDevice.default(for: .video), let input = try? AVCaptureDeviceInput(device: dev) else {
                NSLog("amux-screenrec: verdict=camera_bubble_no_camera")
                done(nil); return
            }
            let s = AVCaptureSession()
            s.sessionPreset = .medium
            guard s.canAddInput(input) else { NSLog("amux-screenrec: verdict=camera_bubble_no_camera reason=input_refused"); done(nil); return }
            s.addInput(input)
            let layer = AVCaptureVideoPreviewLayer(session: s)
            layer.videoGravity = .resizeAspectFill
            self.session = s
            self.show(o, layer: layer)
            DispatchQueue.global(qos: .userInitiated).async {
                s.startRunning()
                DispatchQueue.main.async {
                    NSLog("amux-screenrec: verdict=camera_bubble_shown camera=%@ running=%d", dev.localizedName, s.isRunning ? 1 : 0)
                    done(self.panel.map { UInt32($0.windowNumber) })
                }
            }
        }
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized: start()
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .video) { ok in
                DispatchQueue.main.async {
                    if ok { start() } else { NSLog("amux-screenrec: verdict=camera_bubble_denied"); done(nil) }
                }
            }
        default:
            NSLog("amux-screenrec: verdict=camera_bubble_denied")
            done(nil)
        }
    }

    /// The bottom-right corner of what is recorded: the region, or the display.
    private func show(_ o: ScreenRecOptions, layer: CALayer?) {
        let screen = NSScreen.screens.first { ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value == (o.displayID ?? CGMainDisplayID()) } ?? NSScreen.main
        guard let sc = screen else { return }
        var area = sc.visibleFrame
        if let r = o.rect {   // display points, top-left origin, to Cocoa coordinates
            area = NSRect(x: sc.frame.minX + r.minX, y: sc.frame.maxY - r.maxY, width: r.width, height: r.height)
        }
        let side = min(CameraBubble.size, min(area.width, area.height) / 3)
        let frame = NSRect(x: area.maxX - side - 24, y: area.minY + 24, width: side, height: side)
        let p = NSPanel(contentRect: frame, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        p.level = .floating
        p.isOpaque = false
        p.backgroundColor = .clear
        p.hasShadow = true
        p.isMovableByWindowBackground = true     // drag it out of the way
        p.hidesOnDeactivate = false
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        p.sharingType = .readOnly                // it is meant to be in the recording
        let v = NSView(frame: NSRect(origin: .zero, size: frame.size))
        v.wantsLayer = true
        v.layer?.cornerRadius = side / 2
        v.layer?.masksToBounds = true
        v.layer?.borderWidth = 3
        v.layer?.borderColor = NSColor.white.withAlphaComponent(0.85).cgColor
        v.layer?.backgroundColor = NSColor.darkGray.cgColor
        if let l = layer { l.frame = v.bounds; v.layer?.addSublayer(l) }
        p.contentView = v
        if desktopTestQuiet { p.alphaValue = 0; p.ignoresMouseEvents = true }
        p.orderFrontRegardless()
        panel = p
    }

    func close(why: String) {
        live = false
        guard panel != nil || session != nil else { return }
        let s = session
        session = nil
        panel?.orderOut(nil)
        panel = nil
        if let s = s { DispatchQueue.global(qos: .utility).async { s.stopRunning() } }
        NSLog("amux-screenrec: verdict=camera_bubble_closed why=%@ camera_was_on=%d", why, s == nil ? 0 : 1)
    }
}
