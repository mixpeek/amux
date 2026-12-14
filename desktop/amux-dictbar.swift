import Cocoa
import AVFoundation
import AudioToolbox
import ApplicationServices

// Dictation into any app (owner, 2026-12-12: "make it as smooth as" Athena's,
// "across the entire Mac experience. And it's global."). Athena, studied from
// its bundle: a small pill floats on every Space without ever taking focus,
// docked at the bottom, left or right edge of the screen; dragging it shows
// the three drop zones and it snaps to the nearest; holding fn dictates into
// the app in front and the text is pasted at the caret.
//
// Here: GlobalDictation listens for 🌐 held while ANOTHER app is in front (the
// page keeps 🌐 while amux is in front, amux-workspace.swift), records with the
// on-device recognizer (amux-dictation-core.swift) and pastes the text into
// that app. Two things make it fast:
//   - the microphone starts the moment 🌐 goes down and its audio is kept until
//     the recognizer is ready (a take took ~400 ms to set up, so the first
//     words were lost);
//   - one recognizer is kept ready between takes.
// The take is saved on the server like any other (POST /api/dictate), so it
// shows in Dictation history. Logs: verdict=global_dictation_*.

enum DictBarPlace: String { case bottom, left, right }

final class GlobalDictation {
    static let shared = GlobalDictation()
    private(set) var bar: DictationBar?

    // 🌐 state, from the global monitor (another app in front).
    private var down = false, used = false, held = false
    private var holdWork: DispatchWorkItem?
    private var monitors: [Any] = []

    // The take.
    private var running = false
    private var stopAsked = false
    private var take: AnyObject?           // DictationTake (macOS 26)
    private var warm: AnyObject?           // the recognizer kept ready
    private var warming = false
    private var engine: AVAudioEngine?
    private var pending: [AVAudioPCMBuffer] = []
    private let lock = NSLock()
    private var pressedAt = Date()
    private var micAt: Date?
    private var target: NSRunningApplication?

    /// Words and microphone the pages' dictation uses (Dictation settings), as
    /// the last page take sent them (amux-dictation.swift).
    var hints: [String] {
        get { UserDefaults.standard.stringArray(forKey: "globalDictationHints") ?? [] }
        set { UserDefaults.standard.set(Array(newValue.prefix(200)), forKey: "globalDictationHints") }
    }
    var input: String {
        get { UserDefaults.standard.string(forKey: "globalDictationInput") ?? "" }
        set { UserDefaults.standard.set(newValue, forKey: "globalDictationInput") }
    }

    func start() {
        guard #available(macOS 26.0, *) else { dlog("verdict=global_dictation_off why=needs_macos_26"); return }
        // A quiet test copy never shows a bar or listens to the owner's keys.
        guard !desktopTestMode || ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_DICTBAR"] == "1" else { return }
        let b = DictationBar()
        b.onClick = { [weak self] in self?.clicked() }
        bar = b
        if !UserDefaults.standard.bool(forKey: "dictationBarHidden") { b.show() }
        // Takes saved while the server could not be reached go now, then every 30 s.
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in self?.flushOutbox() }
        if let m = NSEvent.addGlobalMonitorForEvents(matching: [.flagsChanged, .keyDown], handler: { [weak self] e in self?.globalEvent(e) }) {
            monitors.append(m)
        }
        // 🌐 let go after amux came to the front mid-take.
        if let m = NSEvent.addLocalMonitorForEvents(matching: [.flagsChanged], handler: { [weak self] e in
            if e.keyCode == 63, !e.modifierFlags.contains(.function), self?.held == true { self?.globeChanged(down: false) }
            return e
        }) { monitors.append(m) }
        dlog("verdict=global_dictation_ready accessibility=\(AXIsProcessTrusted() ? 1 : 0) place=\(b.place.rawValue)")
        DispatchQueue.main.asyncAfter(deadline: .now() + 3) { [weak self] in self?.prepare() }
    }

    // ── 🌐 ──

    /// An app that already dictates on a held fn: both would paste the same words.
    private func fnOwner() -> String? { fnOwnerName }

    private func globalEvent(_ e: NSEvent) {
        if e.type == .flagsChanged {
            if e.keyCode == 63 { globeChanged(down: e.modifierFlags.contains(.function)) }
            else if down { used = true; cancelPrelisten() }
            return
        }
        // A key with 🌐 (fn+arrow is Home or End) is not dictation.
        if down && !held { used = true; cancelPrelisten() }
    }

    private func globeChanged(down isDown: Bool) {
        if isDown {
            guard !down else { return }
            down = true; used = false
            if running { return }   // a take started by a click: 🌐 ends it on release
            if let who = fnOwner() { dlog("verdict=global_dictation_fn_left_to app=\(who.replacingOccurrences(of: " ", with: "_"))"); used = true; return }
            pressedAt = Date()
            target = NSWorkspace.shared.frontmostApplication
            startMic()   // listening already, in case this is a hold
            holdWork?.cancel()
            let w = DispatchWorkItem { [weak self] in
                guard let self = self, self.down, !self.used else { return }
                self.held = true
                self.begin(how: "fn")
            }
            holdWork = w
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.2, execute: w)
        } else {
            guard down else { return }
            down = false
            holdWork?.cancel()
            if held { held = false; finish() }
            else if running { finish() }       // 🌐 tapped during a clicked take
            else { cancelPrelisten() }
        }
    }

    private func clicked() {
        if running { finish(); return }
        let front = NSWorkspace.shared.frontmostApplication
        // amux in front: the page dictates into its own box, as 🌐🌐 does there.
        if front?.processIdentifier == ProcessInfo.processInfo.processIdentifier {
            (NSApp.delegate as? AppDelegate)?.sendGlobe("Globe Globe")
            return
        }
        target = front
        pressedAt = Date()
        startMic()
        begin(how: "click")
    }

    // ── The take ──

    /// A recognizer ready for the next take, so a take starts with no setup.
    private func prepare() {
        guard #available(macOS 26.0, *), warm == nil, !warming else { return }
        warming = true
        let h = hints
        Task { @MainActor in
            defer { self.warming = false }
            do { self.warm = try await DictationTake(hints: h) }
            catch { dlog("verdict=global_dictation_prepare_failed error=\(error.localizedDescription)") }
        }
    }

    private var listening = false
    private var fileFeed = false

    private func startMic() {
        guard !listening else { return }
        // A test copy hears a file (AMUX_DESKTOP_DICTATION_FILE), never the room.
        if desktopTestMode, let path = ProcessInfo.processInfo.environment["AMUX_DESKTOP_DICTATION_FILE"],
           let f = try? AVAudioFile(forReading: URL(fileURLWithPath: path)) {
            pending = []
            listening = true; fileFeed = true; micAt = Date()
            while f.framePosition < f.length, let b = AVAudioPCMBuffer(pcmFormat: f.processingFormat, frameCapacity: 1600),
                  (try? f.read(into: b, frameCount: 1600)) != nil, b.frameLength > 0 { heard(b) }
            return
        }
        guard AVCaptureDevice.authorizationStatus(for: .audio) == .authorized else { return }
        let e = AVAudioEngine()
        let node = e.inputNode
        let name = input
        if !name.isEmpty, let dev = recorderInputDevices().first(where: { $0.name == name }), let unit = node.audioUnit {
            var id = dev.id
            let st = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &id,
                                          UInt32(MemoryLayout<AudioDeviceID>.size))
            if st != noErr { dlog("verdict=global_dictation_input_switch_failed status=\(st)") }
        }
        let fmt = node.outputFormat(forBus: 0)
        guard fmt.sampleRate > 0, fmt.channelCount > 0 else { dlog("verdict=global_dictation_no_input"); return }
        pending = []
        node.installTap(onBus: 0, bufferSize: 1024, format: fmt) { [weak self] buf, _ in self?.heard(buf) }
        e.prepare()
        do {
            try e.start()
            engine = e
            listening = true
            micAt = Date()
        } catch {
            node.removeTap(onBus: 0)
            dlog("verdict=global_dictation_mic_failed error=\(error.localizedDescription)")
        }
    }

    /// Audio before the recognizer is ready waits in `pending`, then goes in first.
    private func heard(_ buf: AVAudioPCMBuffer) {
        lock.lock()
        if #available(macOS 26.0, *), let t = take as? DictationTake {
            lock.unlock()
            t.ingest(buf)
        } else {
            if pending.count < 2000 { pending.append(buf) }
            lock.unlock()
        }
    }

    private func stopMic() {
        engine?.inputNode.removeTap(onBus: 0)
        engine?.stop()
        engine = nil
        listening = false
        fileFeed = false
    }

    private func cancelPrelisten() {
        guard !running else { return }
        stopMic()
        lock.lock(); pending = []; lock.unlock()
    }

    private func begin(how: String) {
        guard #available(macOS 26.0, *) else { return }
        guard !running else { return }
        switch fileFeed ? .authorized : AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized: break
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .audio) { _ in }
            bar?.say("Allow amux the microphone, then try again")
            return
        default:
            bar?.say("Microphone is off for amux in System Settings")
            return
        }
        guard listening else { bar?.say("No microphone"); return }
        running = true
        stopAsked = false
        bar?.recording(true)
        chime("Tink")
        let t0 = Date()
        let h = hints
        Task { @MainActor in
            do {
                let t: DictationTake
                if let w = self.warm as? DictationTake { t = w; self.warm = nil } else { t = try await DictationTake(hints: h) }
                t.onLevel = { [weak self] v in self?.bar?.level(v) }
                let early: [AVAudioPCMBuffer] = self.lock.withLock {
                    let e = self.pending
                    self.pending = []
                    for b in e { t.ingest(b) }
                    self.take = t
                    return e
                }
                let lost = self.micAt.map { Int($0.timeIntervalSince(self.pressedAt) * 1000) } ?? -1
                dlog("verdict=global_dictation_started how=\(how) setup_ms=\(Int(Date().timeIntervalSince(t0) * 1000)) mic_after_press_ms=\(lost) buffered=\(early.count) app=\(self.target?.bundleIdentifier ?? "-")")
                if self.stopAsked { self.finish() }
            } catch {
                self.running = false
                self.stopMic()
                self.bar?.recording(false)
                let why = (error as? DictationError)?.errorDescription ?? error.localizedDescription
                dlog("verdict=global_dictation_unavailable why=\(why)")
                self.bar?.say("Dictation: \(why)")
            }
        }
    }

    private func finish() {
        guard #available(macOS 26.0, *), running else { return }
        guard let t = take as? DictationTake else { stopAsked = true; return }
        let stopAt = Date()
        stopMic()
        lock.lock(); take = nil; lock.unlock()
        bar?.recording(false)
        chime("Pop")
        Task { @MainActor in
            do {
                let r = try await t.finish()
                self.running = false
                self.prepare()
                guard !r.text.isEmpty else {
                    dlog("verdict=global_dictation_empty ms=\(r.ms)")
                    self.bar?.say("Heard nothing")
                    return
                }
                let pasted = self.paste(r.text)
                if pasted { self.watchEdits(of: r.text) }
                self.lastStopToTextMs = Int(Date().timeIntervalSince(stopAt) * 1000)
                let words = r.text.split(whereSeparator: { $0 == " " || $0 == "\n" }).count
                let ms = Int(stopAt.timeIntervalSince(self.pressedAt) * 1000)
                dlog("verdict=global_dictation_done words=\(words) ms=\(ms) finish_ms=\(r.finishMs) stop_to_text_ms=\(Int(Date().timeIntervalSince(stopAt) * 1000)) pasted=\(pasted ? 1 : 0) app=\(self.target?.bundleIdentifier ?? "-")")
                self.save(r, ms: ms)
            } catch {
                self.running = false
                self.prepare()
                dlog("verdict=global_dictation_failed error=\(error.localizedDescription)")
                self.bar?.say("Dictation failed")
            }
        }
    }

    /// The text goes in at the caret of the app in front: through the
    /// clipboard and ⌘V (as Athena and Wispr Flow do), then the clipboard is
    /// put back. Without Accessibility the text stays on the clipboard.
    var lastText = ""
    private(set) var lastStopToTextMs = 0

    private func paste(_ text: String) -> Bool {
        lastText = text
        // A test copy leaves the owner's clipboard and keys alone unless asked.
        if desktopTestMode && ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_PASTE"] != "1" { return false }
        let pb = NSPasteboard.general
        let saved: [[NSPasteboard.PasteboardType: Data]] = (pb.pasteboardItems ?? []).map { item in
            var d: [NSPasteboard.PasteboardType: Data] = [:]
            for ty in item.types { if let v = item.data(forType: ty) { d[ty] = v } }
            return d
        }
        pb.clearContents()
        let item = NSPasteboardItem()
        item.setString(text, forType: .string)
        // Clipboard managers skip these (nspasteboard.org).
        item.setData(Data(), forType: NSPasteboard.PasteboardType("org.nspasteboard.TransientType"))
        item.setData(Data(), forType: NSPasteboard.PasteboardType("org.nspasteboard.AutoGeneratedType"))
        pb.writeObjects([item])
        guard AXIsProcessTrusted() else {
            _ = AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary)
            bar?.say("Copied. Allow amux in Accessibility to paste")
            dlog("verdict=global_dictation_paste_refused why=no_accessibility")
            return false
        }
        let ours = pb.changeCount
        let src = CGEventSource(stateID: .combinedSessionState)
        let v = CGEvent(keyboardEventSource: src, virtualKey: 9, keyDown: true)
        let vUp = CGEvent(keyboardEventSource: src, virtualKey: 9, keyDown: false)
        v?.flags = .maskCommand
        vUp?.flags = .maskCommand
        v?.post(tap: .cghidEventTap)
        vUp?.post(tap: .cghidEventTap)
        // The app reads the clipboard when it handles ⌘V; then it is put back.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) {
            guard pb.changeCount == ours, !saved.isEmpty else { return }
            pb.clearContents()
            let items: [NSPasteboardItem] = saved.map { d in
                let it = NSPasteboardItem()
                for (ty, v) in d { it.setData(v, forType: ty) }
                return it
            }
            pb.writeObjects(items)
        }
        return true
    }

    /// Kept on the server like a page's take, so Dictation history has it.
    // ── History saves survive no network ──
    // The text is pasted on the Mac with or without a connection; the take's
    // history row and audio go to the server. A save that cannot reach it used
    // to be dropped (owner, 2026-12-12: offline and spotty networks lose nothing
    // and duplicate nothing). Each take is written to this folder first, sent
    // with its clip id, and removed once the server has it; the server returns
    // the saved row for a clip it already has (dictation.rs clip_id), so a
    // resend after a lost answer is never a second row.
    static var outboxDir: URL {
        if let p = ProcessInfo.processInfo.environment["AMUX_DICTATION_OUTBOX"], !p.isEmpty { return URL(fileURLWithPath: p) }
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSHomeDirectory() + "/Library/Application Support")
        return base.appendingPathComponent("Amux/DictationOutbox")
    }
    private var sending = Set<String>()
    private var flushTimer: Timer?

    private func save(_ r: DictationResult, ms: Int) {
        var body: [String: Any] = ["text": r.text, "engine": "apple", "mime": "audio/mp4", "dur_ms": ms,
                                   "session": "", "source": "mac_global", "app": target?.localizedName ?? ""]
        if let a = r.audio { body["audio"] = a.base64EncodedString() }
        let clip = "m" + UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased().prefix(20)
        let dir = Self.outboxDir
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try JSONSerialization.data(withJSONObject: body).write(to: dir.appendingPathComponent(clip + ".json"), options: .atomic)
        } catch {
            // No disk: send it once from memory, as before.
            dlog("verdict=global_dictation_outbox_write_failed error=\(error.localizedDescription)")
            (NSApp.delegate as? AppDelegate)?.api("/api/dictate?clip=" + clip, method: "POST", body: body) { obj in
                if obj == nil { dlog("verdict=global_dictation_save_failed queued=0") }
            }
            return
        }
        send(clip)
    }

    /// Sends one queued take. Kept on any failure; dropped only when the
    /// server has it, or refused its audio as unreadable (a resend sends the
    /// same bytes and is refused again).
    private func send(_ clip: String) {
        guard !sending.contains(clip) else { return }
        let file = Self.outboxDir.appendingPathComponent(clip + ".json")
        guard let data = try? Data(contentsOf: file), let body = try? JSONSerialization.jsonObject(with: data) else { return }
        sending.insert(clip)
        (NSApp.delegate as? AppDelegate)?.api("/api/dictate?clip=" + clip, method: "POST", body: body) { [weak self] obj in
            guard let self else { return }
            self.sending.remove(clip)
            let o = obj as? [String: Any]
            if o?["text"] != nil || (o?["code"] as? String) == "audio_unreadable" {
                try? FileManager.default.removeItem(at: file)
                dlog("verdict=global_dictation_saved clip=\(clip) replayed=\((o?["replayed"] as? Bool) == true ? 1 : 0) refused=\(o?["text"] == nil ? 1 : 0)")
                self.flushOutbox()
            } else {
                dlog("verdict=global_dictation_save_queued clip=\(clip) error=\((o?["error"] as? String ?? "no answer").prefix(80))")
                self.scheduleFlush()
            }
        }
    }

    /// Every queued take, oldest first. Runs at start, after each save that
    /// reached the server, and every 30 s while anything waits.
    func flushOutbox() {
        let files = ((try? FileManager.default.contentsOfDirectory(at: Self.outboxDir, includingPropertiesForKeys: [.creationDateKey])) ?? [])
            .filter { $0.pathExtension == "json" }
            .sorted { ((try? $0.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast)
                    < ((try? $1.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast) }
        if files.isEmpty { flushTimer?.invalidate(); flushTimer = nil; return }
        dlog("verdict=global_dictation_outbox_flush waiting=\(files.count)")
        for f in files { send(f.deletingPathExtension().lastPathComponent) }
    }

    private func scheduleFlush() {
        guard flushTimer == nil else { return }
        flushTimer = Timer.scheduledTimer(withTimeInterval: 30, repeats: true) { [weak self] _ in self?.flushOutbox() }
    }

    private func chime(_ name: String) {
        guard !desktopTestMode, let s = NSSound(named: name) else { return }
        s.volume = 0.3
        s.play()
    }
}

// ── The bar ──

/// A panel that never takes focus: clicking it leaves the app you are typing in in front.
private final class BarPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

private func floatingPanel(_ r: NSRect) -> NSPanel {
    let p = BarPanel(contentRect: r, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
    p.isFloatingPanel = true
    p.level = .statusBar
    p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
    p.isOpaque = false
    p.backgroundColor = .clear
    p.hasShadow = false
    p.hidesOnDeactivate = false
    p.becomesKeyOnlyIfNeeded = true
    p.isMovable = false
    return p
}

final class DictationBar {
    enum Shows { case idle, hover, recording, message }
    private let panel: NSPanel
    private let view: BarView
    private var zones: NSPanel?
    private(set) var place: DictBarPlace
    private(set) var shows = Shows.idle
    private var messageWork: DispatchWorkItem?
    private var startedAt = Date()
    private var ticker: Timer?
    var onClick: (() -> Void)?

    static let gap: CGFloat = 6
    static let zoneLength: CGFloat = 240, zoneThickness: CGFloat = 44, zoneGap: CGFloat = 8

    init() {
        place = DictBarPlace(rawValue: UserDefaults.standard.string(forKey: "dictationBarPlace") ?? "") ?? .bottom
        panel = floatingPanel(NSRect(x: 0, y: 0, width: 60, height: 20))
        view = BarView(frame: panel.contentView!.bounds)
        view.autoresizingMask = [.width, .height]
        panel.contentView = view
        view.bar = self
        panel.title = "amux dictation"
        panel.setAccessibilityLabel("amux dictation")
        NotificationCenter.default.addObserver(forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main) { [weak self] _ in
            self?.layout(animated: false)
        }
    }

    func show() { layout(animated: false); panel.orderFrontRegardless() }
    var frame: NSRect { panel.frame }
    var visible: Bool { panel.isVisible }
    var label: String { view.labelText }
    private var testPointer: NSPoint?
    private var pointer: NSPoint { testPointer ?? NSEvent.mouseLocation }

    func testDrag(to p: NSPoint, release: Bool) {
        testPointer = NSPoint(x: panel.frame.midX, y: panel.frame.midY)
        pressed()
        for i in 1...8 {
            let f = CGFloat(i) / 8
            testPointer = NSPoint(x: dragFrom.x + (p.x - dragFrom.x) * f, y: dragFrom.y + (p.y - dragFrom.y) * f)
            dragged()
        }
        if release { released() }
        testPointer = nil
    }
    func hide() { panel.orderOut(nil) }

    var vertical: Bool { place != .bottom }

    /// The screen under the pointer: the bar follows you between displays.
    private func screen() -> NSScreen {
        let m = pointer
        return NSScreen.screens.first(where: { NSMouseInRect(m, $0.frame, false) }) ?? NSScreen.main ?? NSScreen.screens[0]
    }

    /// The pill's size for what it shows, before turning it upright at a side.
    private func pillSize() -> NSSize {
        switch shows {
        case .idle: return NSSize(width: 44, height: 10)
        case .hover: return NSSize(width: 64, height: 26)
        case .recording: return NSSize(width: vertical ? 110 : 150, height: 32)
        case .message: return NSSize(width: 0, height: 0)
        }
    }

    /// Where everything goes: the panel's frame on screen and, inside it, the
    /// pill and the label beside it (a hint, or a message).
    func layout(animated: Bool, in scr: NSScreen? = nil) {
        let vf = (scr ?? screen()).visibleFrame
        var p = pillSize()
        if vertical { p = NSSize(width: p.height, height: p.width) }
        let label = view.labelText
        let font = NSFont.systemFont(ofSize: 12, weight: .medium)
        var l = NSSize.zero
        if !label.isEmpty {
            let w = (label as NSString).size(withAttributes: [.font: font]).width
            l = NSSize(width: ceil(w) + 22, height: 26)
        }
        let g = DictationBar.gap
        var pill = NSRect.zero, lab = NSRect.zero, frame = NSRect.zero
        switch place {
        case .bottom:
            let w = max(p.width, l.width), h = p.height + (l.height > 0 ? l.height + 6 : 0)
            frame = NSRect(x: round(vf.midX - w / 2), y: vf.minY + g, width: w, height: h)
            pill = NSRect(x: round((w - p.width) / 2), y: 0, width: p.width, height: p.height)
            if l.height > 0 { lab = NSRect(x: round((w - l.width) / 2), y: p.height + 6, width: l.width, height: l.height) }
        case .left, .right:
            let w = p.width + (l.width > 0 ? l.width + 6 : 0), h = max(p.height, l.height)
            let x = place == .left ? vf.minX + g : vf.maxX - g - w
            frame = NSRect(x: x, y: round(vf.midY - h / 2), width: w, height: h)
            let px: CGFloat = place == .left ? 0 : w - p.width
            pill = NSRect(x: px, y: round((h - p.height) / 2), width: p.width, height: p.height)
            if l.width > 0 { lab = NSRect(x: place == .left ? p.width + 6 : 0, y: round((h - l.height) / 2), width: l.width, height: l.height) }
        }
        if shows == .message { pill = .zero }
        view.pillRect = pill
        view.labelRect = lab
        // A test copy places the bar at once: a window animation advances only on
        // display refresh, so with the Mac's displays asleep the snap never
        // finished and the bar stayed where it was dropped (2026-12-12, two
        // displays asleep at night; the same build passed that morning).
        if animated && !desktopTestMode {
            NSAnimationContext.runAnimationGroup { c in
                c.duration = 0.14
                c.timingFunction = CAMediaTimingFunction(name: .easeOut)
                panel.animator().setFrame(frame, display: true)
            }
        } else {
            panel.setFrame(frame, display: true)
        }
        view.needsDisplay = true
    }

    // ── States ──

    func setShows(_ s: Shows) {
        guard shows != s else { return }
        shows = s
        layout(animated: true)
    }

    func hover(_ on: Bool) {
        if shows == .recording || shows == .message { return }
        setShows(on ? .hover : .idle)
    }

    func recording(_ on: Bool) {
        messageWork?.cancel()
        view.message = ""
        if on {
            startedAt = Date()
            view.levels = Array(repeating: 0, count: 9)
            ticker?.invalidate()
            ticker = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
                guard let self = self else { return }
                self.view.elapsed = Int(Date().timeIntervalSince(self.startedAt))
                self.view.needsDisplay = true
            }
            view.elapsed = 0
            if !panel.isVisible { panel.orderFrontRegardless() }
            layout(animated: false, in: screen())
            setShows(.recording)
        } else {
            ticker?.invalidate(); ticker = nil
            setShows(view.mouseInside ? .hover : .idle)
            if UserDefaults.standard.bool(forKey: "dictationBarHidden") { hide() }
        }
    }

    func level(_ v: Double) {
        guard shows == .recording else { return }
        view.levels.removeFirst()
        view.levels.append(CGFloat(v))
        view.needsDisplay = true
    }

    func say(_ text: String, seconds: Double = 3, action: (() -> Void)? = nil) {
        messageWork?.cancel()
        messageAction = action
        if !panel.isVisible { panel.orderFrontRegardless() }
        view.message = text
        shows = .message
        layout(animated: true)
        let w = DispatchWorkItem { [weak self] in
            guard let self = self, self.shows == .message else { return }
            self.messageAction = nil
            self.view.message = ""
            self.shows = self.view.mouseInside ? .hover : .idle
            self.layout(animated: true)
            if UserDefaults.standard.bool(forKey: "dictationBarHidden") { self.hide() }
        }
        messageWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds, execute: w)
    }

    // ── Dragging: the bar follows the pointer 1:1, the three drop zones show,
    // and letting go snaps it to the nearest. ──

    private var dragFrom = NSPoint.zero, dragOrigin = NSPoint.zero
    private(set) var dragging = false
    private var nearest = DictBarPlace.bottom

    func pressed() {
        dragFrom = pointer
        dragOrigin = panel.frame.origin
        dragging = false
    }

    func dragged() {
        let m = pointer
        let dx = m.x - dragFrom.x, dy = m.y - dragFrom.y
        if !dragging {
            guard hypot(dx, dy) > 3, shows != .recording else { return }
            dragging = true
            if shows != .idle { shows = .idle; layout(animated: false) ; dragOrigin = NSPoint(x: m.x - panel.frame.width / 2, y: m.y - panel.frame.height / 2); dragFrom = m }
            showZones()
        }
        panel.setFrameOrigin(NSPoint(x: dragOrigin.x + dx, y: dragOrigin.y + dy))
        updateZones(at: m)
    }

    /// What a click on a message does (Undo after a learned word).
    var messageAction: (() -> Void)?

    func released() {
        if !dragging, shows == .message, let a = messageAction {
            messageAction = nil
            messageWork?.cancel()
            view.message = ""
            shows = view.mouseInside ? .hover : .idle
            layout(animated: true)
            a()
            return
        }
        if !dragging { onClick?(); return }
        dragging = false
        let scr = screen()
        place = nearest
        UserDefaults.standard.set(place.rawValue, forKey: "dictationBarPlace")
        zones?.orderOut(nil)
        zones = nil
        shows = view.mouseInside ? .hover : .idle
        layout(animated: true, in: scr)
        dlog("verdict=dictation_bar_moved place=\(place.rawValue)")
    }

    private func zoneRects(_ area: NSRect) -> [(DictBarPlace, NSRect)] {
        let L = DictationBar.zoneLength, T = DictationBar.zoneThickness, G = DictationBar.zoneGap
        return [(.bottom, NSRect(x: round((area.width - L) / 2), y: G, width: L, height: T)),
                (.left, NSRect(x: G, y: round((area.height - L) / 2), width: T, height: L)),
                (.right, NSRect(x: area.width - T - G, y: round((area.height - L) / 2), width: T, height: L))]
    }

    private func showZones() {
        let vf = screen().visibleFrame
        let p = floatingPanel(vf)
        p.ignoresMouseEvents = true
        p.level = .statusBar
        let zv = ZonesView(frame: NSRect(origin: .zero, size: vf.size))
        zv.zones = zoneRects(vf)
        p.contentView = zv
        p.alphaValue = 0
        p.orderFrontRegardless()
        panel.orderFrontRegardless()
        NSAnimationContext.runAnimationGroup { c in c.duration = 0.12; p.animator().alphaValue = 1 }
        zones = p
    }

    private func updateZones(at m: NSPoint) {
        guard let z = zones, let zv = z.contentView as? ZonesView else { return }
        // The pointer moved to another display: the zones follow it.
        let vf = screen().visibleFrame
        if z.frame != vf { z.setFrame(vf, display: false); zv.zones = zoneRects(vf) }
        let local = NSPoint(x: m.x - vf.minX, y: m.y - vf.minY)
        var best = DictBarPlace.bottom, bestD = CGFloat.greatestFiniteMagnitude
        for (pl, r) in zv.zones {
            let d = hypot(local.x - r.midX, local.y - r.midY)
            if d < bestD { bestD = d; best = pl }
        }
        nearest = best
        if zv.hot != best { zv.hot = best; zv.needsDisplay = true }
    }

    func menu() -> NSMenu {
        let m = NSMenu()
        for (t, pl) in [("Dock at Bottom", DictBarPlace.bottom), ("Dock at Left", .left), ("Dock at Right", .right)] {
            let it = NSMenuItem(title: t, action: #selector(BarView.dockAt(_:)), keyEquivalent: "")
            it.representedObject = pl.rawValue
            it.state = place == pl ? .on : .off
            it.target = view
            m.addItem(it)
        }
        m.addItem(.separator())
        let hide = NSMenuItem(title: "Show Only While Dictating", action: #selector(BarView.toggleHidden(_:)), keyEquivalent: "")
        hide.state = UserDefaults.standard.bool(forKey: "dictationBarHidden") ? .on : .off
        hide.target = view
        m.addItem(hide)
        return m
    }

    func dock(_ pl: DictBarPlace) {
        place = pl
        UserDefaults.standard.set(pl.rawValue, forKey: "dictationBarPlace")
        layout(animated: true)
    }

    func setHidden(_ h: Bool) {
        UserDefaults.standard.set(h, forKey: "dictationBarHidden")
        if h { hide() } else { show() }
    }
}

// The amux brand on the floating bar (docs/design/brand-rollout.md): a graphite
// pill, teal for what is live, the brand's error red for recording. The bar
// sits over any app, so it carries amux's own colors, not the system accent.
private enum DictBarColor {
    static let graphite = NSColor(srgbRed: 33/255, green: 33/255, blue: 33/255, alpha: 1)   // #212121
    static let line = NSColor(srgbRed: 63/255, green: 63/255, blue: 63/255, alpha: 1)       // #3F3F3F
    static let accent = NSColor(srgbRed: 20/255, green: 1, blue: 236/255, alpha: 1)         // #14FFEC
    static let text = NSColor(srgbRed: 238/255, green: 238/255, blue: 238/255, alpha: 1)    // #EEEEEE
    static let recording = NSColor(srgbRed: 1, green: 138/255, blue: 138/255, alpha: 1)     // #FF8A8A
}

private final class ZonesView: NSView {
    var zones: [(DictBarPlace, NSRect)] = []
    var hot: DictBarPlace?
    override func draw(_ dirty: NSRect) {
        for (pl, r) in zones {
            let p = NSBezierPath(roundedRect: r, xRadius: min(r.width, r.height) / 2, yRadius: min(r.width, r.height) / 2)
            (pl == hot ? DictBarColor.accent.withAlphaComponent(0.3) : DictBarColor.graphite.withAlphaComponent(0.25)).setFill()
            p.fill()
            p.lineWidth = 1.5
            p.setLineDash([6, 4], count: 2, phase: 0)
            (pl == hot ? DictBarColor.accent : DictBarColor.text.withAlphaComponent(0.7)).setStroke()
            p.stroke()
        }
    }
}

final class BarView: NSView {
    weak var bar: DictationBar?
    var pillRect = NSRect.zero, labelRect = NSRect.zero
    var levels: [CGFloat] = Array(repeating: 0, count: 9)
    var elapsed = 0
    var message = ""
    private(set) var mouseInside = false
    private var hoverWork: DispatchWorkItem?

    var labelText: String {
        guard let b = bar else { return "" }
        if b.shows == .message { return message }
        if b.shows == .hover {
            return GlobalDictation.shared.fnHint
        }
        return ""
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect], owner: self))
    }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func mouseEntered(with e: NSEvent) {
        mouseInside = true
        hoverWork?.cancel()
        if bar?.dragging != true { bar?.hover(true) }
    }
    override func mouseExited(with e: NSEvent) {
        mouseInside = false
        hoverWork?.cancel()
        let w = DispatchWorkItem { [weak self] in if self?.mouseInside == false, self?.bar?.dragging != true { self?.bar?.hover(false) } }
        hoverWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.18, execute: w)
    }
    override func mouseDown(with e: NSEvent) { bar?.pressed() }
    override func mouseDragged(with e: NSEvent) { bar?.dragged() }
    override func mouseUp(with e: NSEvent) { bar?.released() }
    override func rightMouseDown(with e: NSEvent) {
        guard let m = bar?.menu() else { return }
        NSMenu.popUpContextMenu(m, with: e, for: self)
    }
    @objc func dockAt(_ it: NSMenuItem) {
        if let s = it.representedObject as? String, let p = DictBarPlace(rawValue: s) { bar?.dock(p) }
    }
    @objc func toggleHidden(_ it: NSMenuItem) { bar?.setHidden(it.state != .on) }

    // A click on a clear part of the panel goes to the app beneath.
    override func hitTest(_ p: NSPoint) -> NSView? {
        let local = convert(p, from: superview)
        return pillRect.contains(local) || labelRect.contains(local) ? self : nil
    }

    override func draw(_ dirty: NSRect) {
        guard let b = bar else { return }
        if !labelRect.isEmpty { drawLabel(labelText) }
        guard !pillRect.isEmpty else { return }
        let r = pillRect.insetBy(dx: 0.5, dy: 0.5)
        let rad = min(r.width, r.height) / 2
        let pill = NSBezierPath(roundedRect: r, xRadius: rad, yRadius: rad)
        DictBarColor.graphite.withAlphaComponent(b.shows == .idle ? 0.6 : 0.92).setFill()
        pill.fill()
        (b.shows == .recording ? DictBarColor.accent.withAlphaComponent(0.55) : DictBarColor.line).setStroke()
        pill.lineWidth = 1
        pill.stroke()
        switch b.shows {
        case .idle, .message: break
        case .hover: drawMic(in: r)
        case .recording: drawRecording(in: r, vertical: b.vertical)
        }
    }

    private func drawLabel(_ t: String) {
        let r = labelRect.insetBy(dx: 0.5, dy: 0.5)
        let p = NSBezierPath(roundedRect: r, xRadius: r.height / 2, yRadius: r.height / 2)
        DictBarColor.graphite.withAlphaComponent(0.92).setFill()
        p.fill()
        let attrs: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 12, weight: .medium), .foregroundColor: DictBarColor.text]
        let s = (t as NSString).size(withAttributes: attrs)
        (t as NSString).draw(at: NSPoint(x: r.midX - s.width / 2, y: r.midY - s.height / 2), withAttributes: attrs)
    }

    private func drawMic(in r: NSRect) {
        let cfg = NSImage.SymbolConfiguration(pointSize: 13, weight: .semibold)
        guard let img = NSImage(systemSymbolName: "mic.fill", accessibilityDescription: "Dictate")?.withSymbolConfiguration(cfg) else { return }
        let tinted = NSImage(size: img.size, flipped: false) { rect in
            img.draw(in: rect); DictBarColor.accent.set(); rect.fill(using: .sourceAtop); return true
        }
        tinted.draw(in: NSRect(x: r.midX - img.size.width / 2, y: r.midY - img.size.height / 2, width: img.size.width, height: img.size.height))
    }

    private func drawRecording(in r: NSRect, vertical: Bool) {
        // Laid out across; at a side the same drawing turned upright.
        NSGraphicsContext.saveGraphicsState()
        var w = r.width, h = r.height
        if vertical {
            let t = NSAffineTransform()
            t.translateX(by: r.minX, yBy: r.maxY)
            t.rotate(byDegrees: -90)
            t.concat()
            w = r.height; h = r.width
        } else {
            let t = NSAffineTransform(); t.translateX(by: r.minX, yBy: r.minY); t.concat()
        }
        // Red dot.
        DictBarColor.recording.setFill()
        NSBezierPath(ovalIn: NSRect(x: 12, y: h / 2 - 4, width: 8, height: 8)).fill()
        // Level bars.
        let n = levels.count, bw: CGFloat = 3, gapW: CGFloat = 2.5
        let x0: CGFloat = 28
        DictBarColor.accent.setFill()
        for i in 0..<n {
            let v = max(0.12, min(1, levels[i]))
            let bh = max(3, (h - 14) * v)
            NSBezierPath(roundedRect: NSRect(x: x0 + CGFloat(i) * (bw + gapW), y: h / 2 - bh / 2, width: bw, height: bh), xRadius: 1.5, yRadius: 1.5).fill()
        }
        // Elapsed, across only.
        if !vertical {
            let t = String(format: "%d:%02d", elapsed / 60, elapsed % 60)
            let attrs: [NSAttributedString.Key: Any] = [.font: NSFont.monospacedDigitSystemFont(ofSize: 11, weight: .medium), .foregroundColor: DictBarColor.text.withAlphaComponent(0.85)]
            let s = (t as NSString).size(withAttributes: attrs)
            (t as NSString).draw(at: NSPoint(x: w - 34 - s.width, y: h / 2 - s.height / 2), withAttributes: attrs)
        }
        // Stop.
        DictBarColor.text.withAlphaComponent(0.9).setFill()
        NSBezierPath(roundedRect: NSRect(x: w - 22, y: h / 2 - 5, width: 10, height: 10), xRadius: 2, yRadius: 2).fill()
        NSGraphicsContext.restoreGraphicsState()
    }
}

extension GlobalDictation {
    /// What hovering the bar says: how to dictate from here.
    var fnHint: String {
        if let who = fnOwnerName { return "Click to dictate (fn is \(who)'s)" }
        return "Dictate  fn"
    }
    fileprivate var fnOwnerName: String? {
        if desktopTestMode { return nil }
        if !NSRunningApplication.runningApplications(withBundleIdentifier: "com.electron.wispr-flow").isEmpty { return "Wispr Flow" }
        if !NSRunningApplication.runningApplications(withBundleIdentifier: "com.athenaintel.desktop").isEmpty,
           UserDefaults.standard.object(forKey: "globalDictationYieldToAthena") as? Bool ?? true { return "Athena" }
        return nil
    }
}

// ── Test hooks (amux://test/dictbar, test copies only) ──
extension GlobalDictation {
    func test(_ op: String, _ q: [URLQueryItem]) {
        func v(_ k: String) -> String? { q.first { $0.name == k }?.value }
        switch op {
        case "down": globeChanged(down: true)
        case "up": globeChanged(down: false)
        case "tap": globeChanged(down: true); globeChanged(down: false)
        case "fix":
            // The correction rules on (dictated, before, after): what would be learned.
            let c = dictCorrections(dictated: v("d") ?? "", before: v("b") ?? "", after: v("a") ?? "")
            if let n = v("now") { lastText = dictRewritten(before: v("b") ?? "", now: n) ? "rewrite" : "edit"; break }
            lastText = c.first.map { dictTaught(from: $0.0, to: $0.1) ? "\($0.0)->\($0.1)" : "untaught:\($0.0)->\($0.1)" } ?? "none"
        case "click": bar?.onClick?()
        case "hover": bar?.hover(v("on") != "0")
        case "dock": if let p = DictBarPlace(rawValue: v("place") ?? "") { bar?.dock(p) }
        case "drag":
            // A drag from the pill to (x, y) in screen points, as the mouse does it.
            guard let b = bar else { break }
            b.testDrag(to: NSPoint(x: Double(v("x") ?? "") ?? 0, y: Double(v("y") ?? "") ?? 0), release: v("release") != "0")
        default: break
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { [weak self] in self?.writeTestState() }
    }

    func writeTestState() {
        guard let path = ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_STATE"], let b = bar else { return }
        let st: [String: Any] = ["shows": "\(b.shows)", "place": b.place.rawValue, "frame": NSStringFromRect(b.frame),
                                 "visible": b.visible, "running": running, "text": lastText,
                                 "stop_to_text_ms": lastStopToTextMs, "label": b.label]
        if let d = try? JSONSerialization.data(withJSONObject: st) { try? d.write(to: URL(fileURLWithPath: path + ".dictbar")) }
    }
}

// ── Learning from corrections in any app (owner, 2026-12-12: do what Wispr
// Flow does). After a paste, the field it went into is read through
// Accessibility for 60 s. A fix of a dictated word is learned when the text
// SETTLES: Return (a new line, or a chat field emptied by its send, read from
// the last text seen), focus leaving the field (Tab or a click away), or the
// next dictation. Never on a pause: a timer learned half-typed words in Wispr
// Flow and TypeWhisper. Rewrites end the watch (Wispr Flow's guard), and the
// word must pass dictTaught and the server's meta model. A password field is
// never read. Logs: verdict=global_dictation_learned / _learn_undone /
// _learn_asked / _edit_watch_{started,ended why=}.
extension GlobalDictation {
    private static var watch: (el: AXUIElement, dictated: String, base: String, until: Date, last: String)?
    private static var watchTimer: Timer?

    static func axValue(_ el: AXUIElement) -> String? {
        var v: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, kAXValueAttribute as CFString, &v) == .success else { return nil }
        return v as? String
    }

    static func focusedField() -> AXUIElement? {
        let sys = AXUIElementCreateSystemWide()
        var f: CFTypeRef?
        guard AXUIElementCopyAttributeValue(sys, kAXFocusedUIElementAttribute as CFString, &f) == .success, let el = f else { return nil }
        let e = el as! AXUIElement
        var sub: CFTypeRef?
        if AXUIElementCopyAttributeValue(e, kAXSubroleAttribute as CFString, &sub) == .success, (sub as? String) == (kAXSecureTextFieldSubrole as String) { return nil }
        return e
    }

    fileprivate func watchEdits(of dictated: String) {
        // The next dictation settles the last one's field first.
        if let w = GlobalDictation.watch { settle(w, why: "next_dictation") }
        // The app reads the paste a moment after ⌘V.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
            guard let el = GlobalDictation.focusedField(), let base = GlobalDictation.axValue(el), base.contains(dictated.prefix(12)) else {
                dlog("verdict=global_dictation_edit_watch_unavailable")
                return
            }
            GlobalDictation.watch = (el, dictated, base, Date().addingTimeInterval(60), base)
            GlobalDictation.watchTimer?.invalidate()
            GlobalDictation.watchTimer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { _ in GlobalDictation.shared.watchTick() }
            dlog("verdict=global_dictation_edit_watch_started chars=\(base.count)")
        }
    }

    private func endWatch(_ why: String) {
        GlobalDictation.watchTimer?.invalidate()
        GlobalDictation.watchTimer = nil
        GlobalDictation.watch = nil
        dlog("verdict=global_dictation_edit_watch_ended why=\(why)")
    }

    /// The text has settled at `w.last`: learn what was fixed, then stop.
    private func settle(_ w: (el: AXUIElement, dictated: String, base: String, until: Date, last: String), why: String) {
        endWatch(why)
        let now = w.last
        guard now != w.base, !dictRewritten(before: w.base, now: now),
              let f = dictCorrections(dictated: w.dictated, before: w.base, after: now).first, dictTaught(from: f.0, to: f.1) else { return }
        learn(from: f.0, to: f.1)
    }

    fileprivate func watchTick() {
        guard var w = GlobalDictation.watch else { return endWatch("none") }
        if Date() > w.until { return endWatch("timeout") }   // unsettled: nothing is learned
        // Focus left the field (Tab, a click elsewhere, another app).
        if let f = GlobalDictation.focusedField(), !CFEqual(f, w.el) { return settle(w, why: "focus") }
        guard let now = GlobalDictation.axValue(w.el) else { return settle(w, why: "field_gone") }
        // A chat field emptied by its send: Return, read from the last text seen.
        if now.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return settle(w, why: "sent") }
        if dictRewritten(before: w.base, now: now) { return endWatch("rewrite") }
        let returned = now.count > w.last.count && now.hasSuffix("\n") && !w.last.hasSuffix("\n")
        if returned { w.last = String(now.dropLast()); return settle(w, why: "return") }
        if now != w.last { w.last = now; GlobalDictation.watch = w }
    }

    /// The last ten learned words, 1 for undone. Half undone (a bilingual
    /// TypeWhisper user undid about 95%) turns learning into a question.
    private var learnLog: [Int] {
        get { (UserDefaults.standard.array(forKey: "dictationLearnLog") as? [Int]) ?? [] }
        set { UserDefaults.standard.set(Array(newValue.suffix(10)), forKey: "dictationLearnLog") }
    }
    private var askFirst: Bool { let l = learnLog; return l.count >= 4 && Double(l.reduce(0, +)) / Double(l.count) >= 0.5 }

    private var declined: [String] {
        get { UserDefaults.standard.stringArray(forKey: "dictationDeclinedFixes") ?? [] }
        set { UserDefaults.standard.set(Array(newValue.suffix(200)), forKey: "dictationDeclinedFixes") }
    }

    private func learn(from: String, to: String) {
        let key = from.lowercased() + "\u{2192}" + to.lowercased()
        guard !declined.contains(key), let app = NSApp.delegate as? AppDelegate else { return }
        if askFirst {
            dlog("verdict=global_dictation_learn_asked")
            bar?.say("Add \u{201C}\(to)\u{201D} to the dictionary? Click to add", seconds: 8) { [weak self] in
                app.api("/api/dictation/dict", method: "POST", body: ["word": from, "correct": to]) { r in
                    self?.learnLog.append(0)
                    self?.bar?.say(r == nil ? "Could not add it" : "Added \u{201C}\(to)\u{201D}")
                }
            }
            return
        }
        app.api("/api/dictation/dict", method: "POST", body: ["word": from, "correct": to, "learned": true]) { [weak self] obj in
            guard let self = self, let d = obj as? [String: Any] else { dlog("verdict=global_dictation_learn_failed"); return }
            if d["already"] as? Bool == true { return }
            // The server's meta model judged it an everyday word.
            if d["added"] as? Bool == false { dlog("verdict=global_dictation_learn_judged_skip"); return }
            let id = (d["id"] as? Int).map(String.init) ?? ""
            dlog("verdict=global_dictation_learned words=\(from.split(separator: " ").count)")
            self.learnLog.append(0)
            self.bar?.say("Learned \u{201C}\(to)\u{201D} \u{00B7} click to undo", seconds: 6) { [weak self] in
                self?.declined.append(key)
                if var l = self?.learnLog, !l.isEmpty { l[l.count - 1] = 1; self?.learnLog = l }
                guard !id.isEmpty else { return }
                app.api("/api/dictation/dict/" + id, method: "DELETE") { r in
                    dlog("verdict=global_dictation_learn_\(r == nil ? "undo_failed" : "undone")")
                    self?.bar?.say(r == nil ? "Could not undo" : "Removed \u{201C}\(to)\u{201D}")
                }
            }
        }
    }
}

private func dictWordKey(_ w: Substring) -> String {
    var s = String(w)
    let lead = CharacterSet(charactersIn: " \"'([{"), trail = CharacterSet(charactersIn: " \"'.,;:!?)]}")
    while let c = s.unicodeScalars.first, lead.contains(c) { s.removeFirst() }
    while let c = s.unicodeScalars.last, trail.contains(c) { s.removeLast() }
    return s
}

/// The words an edit replaced in dictated text, as app.js _dictCorrections.
func dictCorrections(dictated: String, before: String, after: String) -> [(String, String)] {
    let a = before.split(whereSeparator: { $0.isWhitespace }), b = after.split(whereSeparator: { $0.isWhitespace })
    var i = 0
    while i < a.count && i < b.count && a[i] == b[i] { i += 1 }
    var ja = a.count, jb = b.count
    while ja > i && jb > i && a[ja - 1] == b[jb - 1] { ja -= 1; jb -= 1 }
    let from = a[i..<ja].map(dictWordKey).filter { !$0.isEmpty }, to = b[i..<jb].map(dictWordKey).filter { !$0.isEmpty }
    if from.isEmpty || to.isEmpty || from.count > 3 || to.count > 3 { return [] }
    if i == 0 && ja == a.count && a.count > 1 { return [] }
    let heard = Set(dictated.split(whereSeparator: { $0.isWhitespace }).map { dictWordKey($0).lowercased() })
    if !from.allSatisfy({ heard.contains($0.lowercased()) }) { return [] }
    let f = from.joined(separator: " "), t = to.joined(separator: " ")
    return f == t ? [] : [(f, t)]
}

/// 0 to 1: how alike two texts are (letters and digits, any case), as app.js _dictLikeness.
func dictLikeness(_ a: String, _ b: String) -> Double {
    func norm(_ s: String) -> [Character] { Array(s.lowercased().filter { $0.isLetter || $0.isNumber }) }
    let x = norm(a), y = norm(b)
    guard !x.isEmpty, !y.isEmpty else { return 0 }
    if x == y { return 1 }
    var prev = Array(0...y.count)
    for i in 1...x.count {
        var cur = [i] + Array(repeating: 0, count: y.count)
        for j in 1...y.count { cur[j] = min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (x[i - 1] == y[j - 1] ? 0 : 1)) }
        prev = cur
    }
    return 1 - Double(prev[y.count]) / Double(max(x.count, y.count))
}

/// Wispr Flow's rewrite guard, as app.js _dictRewritten.
func dictRewritten(before: String, now: String) -> Bool {
    if before.count > 4000 || now.count > 4000 { return false }
    return 1 - dictLikeness(before, now) > 0.2 + 0.4 / (1 + Double(before.count) / 30)
}

/// Whether heard -> typed teaches the dictionary, as app.js _dictTaught.
func dictTaught(from: String, to: String) -> Bool {
    let t = to.trimmingCharacters(in: .whitespaces)
    if t.isEmpty || t == from.trimmingCharacters(in: .whitespaces) { return false }
    // A possessive is never learned, added or taken off (as app.js _dictTaught).
    func poss(_ x: String) -> String {
        var y = x.trimmingCharacters(in: .whitespaces)
        for suf in ["'s", "\u{2019}s", "'S", "\u{2019}S"] where y.hasSuffix(suf) { y.removeLast(2) }
        return y
    }
    if t.hasSuffix("'s") || t.hasSuffix("\u{2019}s") || poss(t) == poss(from) { return false }
    // A number edit ("90%" to "95%") is a change of mind, not a mishearing (TypeWhisper refuses them).
    let digit = CharacterSet.decimalDigits
    if t.rangeOfCharacter(from: digit) != nil,
       from.rangeOfCharacter(from: digit) != nil || t.unicodeScalars.allSatisfy({ digit.contains($0) || " .,%$:+-".unicodeScalars.contains($0) }) { return false }
    if dictLikeness(from, t) < 0.4 { return false }
    return t.rangeOfCharacter(from: CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789&+#@._-")) != nil
        || t.filter { !$0.isWhitespace }.count >= 6
}
