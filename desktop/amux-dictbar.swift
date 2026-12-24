import Cocoa
import AVFoundation
import AudioToolbox
import ApplicationServices
import Carbon.HIToolbox
import WebKit
import CoreAudio

// Dictation into any app (owner, 2026-12-12: "make it as smooth as" Athena's,
// "across the entire Mac experience. And it's global."). Athena, studied from
// its bundle: a small pill floats on every Space without ever taking focus,
// docked at the bottom, left or right edge of the screen; dragging it shows
// the three drop zones and it snaps to the nearest; holding fn dictates into
// the app in front and the text is pasted at the caret. Esc cancels a take and
// Undo brings it back, ⌘⌃V pastes the last one again, and a take ends after 15
// minutes. Ours does those too, and can also be left anywhere (amux-dictbar-core.swift).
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
    private var take: DictTake?            // DictationTake on macOS 26, else RelayTake
    private var warm: AnyObject?           // the recognizer kept ready
    private var warming = false
    private var engine: AVAudioEngine?
    private var pending: [AVAudioPCMBuffer] = []
    private let lock = NSLock()
    private var pressedAt = Date()
    private var micAt: Date?
    private var target: NSRunningApplication?
    private var cancelAsked = false
    /// Command mode: the text selected when a take began with ⌃ held. The take
    /// is then an instruction for it ("make this shorter"), sent to
    /// /api/dictation/command, and the answer replaces the selection.
    private var commandSelection: String?
    /// amux://test/dictbar?op=command&selection=...: a test copy's stand-in for ⌃ and a selection.
    fileprivate static var testCommand: String?
    fileprivate var takeSerial = 0         // one more per take: a late restore knows a new take began
    private var limitWork: DispatchWorkItem?
    private var limitWarn: DispatchWorkItem?
    private var escKey: EventHotKeyRef?
    // Dictating in amux itself (pageMessage), and the silent microphone.
    fileprivate var pageInfo: [String: Any] = [:]
    fileprivate var amuxHeld = false
    fileprivate var startedUp: TimeInterval = 0, endedUp: TimeInterval = 0
    fileprivate var levelsSeen = 0, peak = 0.0
    fileprivate var silentMic: (name: String, at: Date)?

    /// The dictionary, as the server has it: applied to the words before they
    /// are pasted (dictApply). Kept here, so a take with no connection has it.
    private(set) var dictionary: [DictRow] {
        get { (UserDefaults.standard.array(forKey: "globalDictationDict") as? [[String]] ?? []).compactMap { $0.count == 2 ? DictRow(heard: $0[0], written: $0[1]) : nil } }
        set { UserDefaults.standard.set(newValue.map { [$0.heard, $0.written] }, forKey: "globalDictationDict") }
    }

    /// Reads the dictionary again: at start, after each take and after a word
    /// is learned, so one added on the phone reaches the next take here.
    func refreshDictionary() {
        refreshServerEngine()
        refreshServerSettings()
        (NSApp.delegate as? AppDelegate)?.api("/api/dictation/dict") { [weak self] obj in
            guard let self = self, let rows = obj as? [[String: Any]] else { dlog("verdict=global_dictation_dict_unread kept=\(self?.dictionary.count ?? 0)"); return }
            let now = rows.prefix(500).compactMap { d -> DictRow? in
                guard let w = d["word"] as? String, !w.isEmpty else { return nil }
                return DictRow(heard: w, written: d["correct"] as? String ?? "")
            }
            guard now != self.dictionary else { return }
            self.dictionary = now
            dlog("verdict=global_dictation_dict_read words=\(now.count)")
        }
    }

    /// Words and microphone the pages' dictation uses (Dictation settings), as
    /// the last page take sent them (amux-dictation.swift).
    var hints: [String] {
        get { UserDefaults.standard.stringArray(forKey: "globalDictationHints") ?? [] }
        set { UserDefaults.standard.set(Array(newValue.prefix(200)), forKey: "globalDictationHints") }
    }
    /// What the recognizer is told to expect: the dictionary first, then the
    /// pages' words. A Mac where no page had dictated yet had none.
    var expected: [String] {
        var seen = Set<String>()
        return Array((dictionary.map { $0.written.isEmpty ? $0.heard : $0.written } + hints).filter { seen.insert($0).inserted }.prefix(200))
    }
    var input: String {
        get { UserDefaults.standard.string(forKey: "globalDictationInput") ?? "" }
        set { UserDefaults.standard.set(newValue, forKey: "globalDictationInput") }
    }

    var available: Bool { !desktopTestMode || ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_DICTBAR"] == "1" }
    func start() {
        // A quiet test copy never shows a bar or listens to the owner's keys.
        guard available else { return }
        let b = DictationBar()
        b.onClick = { [weak self] in self?.clicked() }
        b.onCancel = { [weak self] in self?.cancel() }
        b.onRecord = { [weak self] in self?.record($0) }
        bar = b
        if !UserDefaults.standard.bool(forKey: "dictationBarHidden") { b.show() }
        // Takes saved while the server could not be reached go now, then every 30 s.
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in self?.flushOutbox() }
        // A test presses its own keys (amux://test/dictbar). One that heard the
        // owner's lost a take whenever he typed as it began (2026-12-17).
        if !desktopTestMode, let m = NSEvent.addGlobalMonitorForEvents(matching: [.flagsChanged, .keyDown], handler: { [weak self] e in self?.globalEvent(e) }) {
            monitors.append(m)
        }
        // The hold key let go after amux came to the front mid-take; and a hold
        // key other than 🌐 pressed in amux dictates into the page, as 🌐 does
        // there (amux-workspace.swift has 🌐).
        if let m = NSEvent.addLocalMonitorForEvents(matching: [.flagsChanged, .keyDown], handler: { [weak self] e in
            guard let self = self else { return e }
            if e.type == .flagsChanged, self.held, Self.prefs.hold.isDown(keyCode: e.keyCode, flags: e.modifierFlags.rawValue) == false {
                self.globeChanged(down: false, at: e.timestamp)
            } else if !desktopTestMode {
                self.amuxFrontKey(keyCode: e.type == .flagsChanged ? e.keyCode : nil, flags: e.modifierFlags.rawValue)
            }
            return e
        }) { monitors.append(m) }
        adoptLeftovers()
        syncStandingGlobe()
        NotificationCenter.default.addObserver(forName: NSApplication.willTerminateNotification, object: nil, queue: nil) { [weak self] _ in
            self?.standingGlobe = false
            self?.releaseHolds(why: "quit", globeDelay: 0)
        }
        if let why = applyChord() { dlog("verdict=global_dictation_toggle_key_refused why=\(why.replacingOccurrences(of: " ", with: "_"))") }
        dlog("verdict=global_dictation_ready accessibility=\(AXIsProcessTrusted() ? 1 : 0) place=\(b.place.rawValue) hold_key=\(Self.prefs.holdKey) toggle_key=\(Self.prefs.toggleChord.isEmpty ? "-" : Self.prefs.toggleChord) mute_output=\(Self.prefs.muteOutput ? 1 : 0)")
        DispatchQueue.main.asyncAfter(deadline: .now() + 3) { [weak self] in self?.prepare(); self?.refreshDictionary() }
        // ⌘⌃V pastes the last dictation again (Athena's shortcut). A quiet test
        // copy takes none of the owner's keys.
        if !desktopTestMode { registerKey(kVK_ANSI_V, cmdKey | controlKey, id: 6, name: "paste_last") }
    }

    // ── Keys from any app (Carbon: the press goes to us, not the app in front) ──

    @discardableResult
    private func registerKey(_ code: Int, _ mods: Int, id: UInt32, name: String) -> EventHotKeyRef? {
        var ref: EventHotKeyRef?
        let st = RegisterEventHotKey(UInt32(code), UInt32(mods), EventHotKeyID(signature: OSType(0x616D7578), id: id), GetApplicationEventTarget(), 0, &ref)
        if st != noErr { dlog("verdict=global_dictation_key_refused key=\(name) status=\(st)") }
        return ref
    }

    /// Esc is ours only while a take runs.
    private func holdEscape(_ on: Bool) {
        if on, escKey == nil, !desktopTestMode { escKey = registerKey(kVK_Escape, 0, id: 5, name: "escape") }
        if !on, let k = escKey { UnregisterEventHotKey(k); escKey = nil }
    }

    /// Pastes the last dictation again, into whatever is in front now.
    func pasteLast() {
        if let who = fnOwner() { dlog("verdict=global_dictation_paste_last_left_to app=\(who.replacingOccurrences(of: " ", with: "_"))"); return }
        guard !running, !lastText.isEmpty else { bar?.say("No dictation to paste yet"); return }
        let said = lastText
        if isAmux(inFront()), let c = pageToType() { typeInPage(said, c) {}; return }
        let pasted = paste(joined(said, app: NSWorkspace.shared.frontmostApplication))
        lastText = said
        dlog("verdict=global_dictation_paste_last pasted=\(pasted ? 1 : 0)")
    }

    /// Esc during a take: nothing is typed. The words are kept for a few
    /// seconds behind Undo, as Athena's are.
    func cancel() {
        guard running, !cancelAsked else { return }
        cancelAsked = true
        finish()
    }

    // ── 🌐 ──

    /// An app that already dictates on a held fn: both would paste the same words.
    /// Only while 🌐 is the hold key: Right ⌥ or Right ⌘ leave fn to that app.
    private func fnOwner() -> String? { Self.prefs.hold == .fn ? fnOwnerName : nil }

    private func globalEvent(_ e: NSEvent) {
        if e.type == .flagsChanged { holdKeyEvent(keyCode: e.keyCode, flags: e.modifierFlags.rawValue, at: e.timestamp); return }
        // A key with 🌐 (fn+arrow is Home or End) is not dictation.
        if down && !held { used = true; cancelPrelisten() }
    }

    /// `at` is when the key moved (NSEvent.timestamp, seconds since boot), so
    /// a busy main thread cannot stretch a tap into a hold: at a load of 150 a
    /// 0.25 s tap read 0.4 s by the time it was handled, and 🌐🌐 missed.
    private func globeChanged(down isDown: Bool, at: TimeInterval = ProcessInfo.processInfo.systemUptime) {
        if isDown {
            guard !down else { return }
            down = true; used = false
            if running { return }   // a take started by a click: 🌐 ends it on release
            if let who = fnOwner() { dlog("verdict=global_dictation_fn_left_to app=\(who.replacingOccurrences(of: " ", with: "_"))"); used = true; sayFnOwner(who); return }
            pressedAt = Date()
            pressedUp = at
            target = NSWorkspace.shared.frontmostApplication
            startMic()   // listening already, in case this is a hold
            holdWork?.cancel()
            let w = DispatchWorkItem { [weak self] in
                guard let self = self, self.down, !self.used else { return }
                self.held = true
                self.begin(how: Self.prefs.hold.rawValue)
            }
            holdWork = w
            // With double tap on, a press is a hold only once it outlasts a
            // tap: a 0.25 s second tap became a hold, and its release ended
            // the take it should have kept open (owner, 2026-12-22: "double
            // click the globe ... it keeps the dictation thing open"). The
            // microphone is already listening, so the wait loses no words.
            let holdAfter = Self.prefs.doubleTapOn ? doubleTap.maxPress + 0.02 : 0.2
            DispatchQueue.main.asyncAfter(deadline: .now() + holdAfter, execute: w)
        } else {
            guard down else { return }
            down = false
            holdWork?.cancel()
            let pressMs = Int((at - pressedUp) * 1000)
            if held {
                held = false
                // The hold timer can run before a late release is handled; by
                // the key's own times this was the second tap of a pair, so
                // the take it started stays open.
                if !used, Self.prefs.doubleTapOn, doubleTap.tap(pressed: pressedUp, released: at) {
                    dlog("verdict=global_dictation_double_tap app=\(target?.bundleIdentifier ?? "-") press_ms=\(pressMs) from=hold stays_open=1")
                    bar?.staysOpen()
                } else { doubleTap.reset(); finish() }
            }
            else if running { finish() }       // 🌐 tapped during a clicked or double-tapped take
            else if !used, Self.prefs.doubleTapOn, doubleTap.tap(pressed: pressedUp, released: at) {
                // 🌐🌐 in any app: hands-free until the next tap (owner,
                // 2026-12-22: "The double click globe thing should work and be
                // configurable in hotkeys"). The microphone this press opened
                // is still listening, so nothing said after the tap is lost.
                dlog("verdict=global_dictation_double_tap app=\(target?.bundleIdentifier ?? "-") press_ms=\(pressMs) stays_open=1")
                begin(how: "double_tap")
            }
            else {
                if !used, Self.prefs.doubleTapOn {
                    // A tap that did not make a pair says why, so a missed 🌐🌐 is in the log.
                    dlog("verdict=global_dictation_tap press_ms=\(pressMs) max_press_ms=\(Int(doubleTap.maxPress * 1000)) paired=0")
                }
                cancelPrelisten()
            }
        }
    }
    private var pressedUp: TimeInterval = 0
    private var doubleTap = DictDoubleTap()

    /// 🌐🌐 and macOS's own Globe action cannot share the key: with "Show
    /// Emoji" or "Start Dictation (press twice)" the same two taps open the
    /// picker or Apple's dictation beside amux's take. While double tap is on
    /// with 🌐 as the hold key, the action is held off (written to the restore
    /// file first, as a take does) and comes back when double tap is turned
    /// off, the key changes, or amux quits; a crash is put back at next launch.
    fileprivate var standingGlobe = false
    func syncStandingGlobe() {
        let want = Self.prefs.hold == .fn && Self.prefs.doubleTapOn && fnOwnerName == nil
        guard want != standingGlobe, let g = Self.globeAction else { return }
        standingGlobe = want
        dlog("verdict=dictation_globe_action op=\(want ? "hold" : "release") how=double_tap_standing \(want ? g.hold() : (running ? "result=kept_for_take" : g.release()))")
    }

    /// A page in amux is dictating, and its own pill shows the take, so the bar
    /// steps aside until the last page take ends: two dictation controls showed
    /// at once (owner, 2026-12-22: "note how theres 2 dictations").
    private var hiddenForPage = false
    func pageTake(_ on: Bool) {
        guard let b = bar, !running else { return }
        if on, b.visible { b.hide(); hiddenForPage = true }
        else if !on, hiddenForPage {
            hiddenForPage = false
            if !UserDefaults.standard.bool(forKey: "dictationBarHidden") { b.show() }
        } else { return }
        dlog("verdict=global_dictation_bar_page_take on=\(on ? 1 : 0)")
    }

    private func clicked() {
        if running { finish(); return }
        pressedAt = Date()
        target = inFront()
        startMic()
        begin(how: "click")
        if isAmux(target) { aimPage() }
    }

    // ── The take ──

    /// A recognizer ready for the next take, so a take starts with no setup.
    private func prepare() {
        guard #available(macOS 26.0, *), warm == nil, !warming else { return }
        warming = true
        let h = expected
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
        pending = []
        do {
            try openMic(e)
            engine = e
            listening = true
            micAt = Date()
            // A device change under the take (AirPods connecting, the default
            // input moving) stops the engine and leaves digital silence; the
            // take reopens the microphone (amux-dictation-core.swift reopenMic).
            configObserver = NotificationCenter.default.addObserver(forName: .AVAudioEngineConfigurationChange, object: e, queue: .main) { [weak self] _ in
                guard let self = self, let e = self.engine else { return }
                e.inputNode.removeTap(onBus: 0)
                e.stop()
                do { try self.openMic(e); dlog("verdict=global_dictation_mic_reopened running=\(self.running ? 1 : 0)") }
                catch { dlog("verdict=global_dictation_mic_reopen_failed error=\(error.localizedDescription)") }
            }
        } catch {
            e.inputNode.removeTap(onBus: 0)
            dlog("verdict=global_dictation_mic_failed error=\(error.localizedDescription)")
        }
    }
    private var configObserver: NSObjectProtocol?

    /// Points `e` at the chosen microphone (or the default), taps it and starts it.
    private func openMic(_ e: AVAudioEngine) throws {
        let node = e.inputNode
        let name = micSilent(input) ? "" : input
        if !name.isEmpty, let dev = recorderInputDevices().first(where: { $0.name == name }), let unit = node.audioUnit {
            var id = dev.id
            let st = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &id,
                                          UInt32(MemoryLayout<AudioDeviceID>.size))
            if st != noErr { dlog("verdict=global_dictation_input_switch_failed status=\(st)") }
        }
        let fmt = node.outputFormat(forBus: 0)
        guard fmt.sampleRate > 0, fmt.channelCount > 0 else {
            dlog("verdict=global_dictation_no_input")
            throw DictationError.unavailable("no microphone input is available")
        }
        node.installTap(onBus: 0, bufferSize: 1024, format: fmt) { [weak self] buf, _ in self?.heard(buf) }
        e.prepare()
        try e.start()
    }

    /// Audio before the recognizer is ready waits in `pending`, then goes in first.
    private func heard(_ buf: AVAudioPCMBuffer) {
        lock.lock()
        if let t = take {
            lock.unlock()
            t.ingest(buf)
        } else {
            if pending.count < 2000 { pending.append(buf) }
            lock.unlock()
        }
    }

    private func stopMic() {
        if let o = configObserver { NotificationCenter.default.removeObserver(o); configObserver = nil }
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

    /// The on-device recognizer when this Mac has one ready, else a recording
    /// the server hears (amux-dictation-relay.swift).
    @MainActor private func newTake(_ hints: [String]) async throws -> DictTake {
        if #available(macOS 26.0, *), !relayOnly {
            if let w = warm as? DictationTake { warm = nil; return w }
            do { return try await DictationTake(hints: hints) } catch DictationError.unavailable(let why) {
                dlog("verdict=global_dictation_relay why=\(why.replacingOccurrences(of: " ", with: "_"))")
            }
        }
        return RelayTake()
    }
    /// Tests: take the older Mac's path on this one.
    private var relayOnly: Bool { desktopTestMode && ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_DICT_RELAY"] == "1" }

    private func begin(how: String) {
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
        guard listening else {
            dlog("verdict=global_dictation_not_listening how=\(how)")
            bar?.say("No microphone")
            return
        }
        running = true
        stopAsked = false
        cancelAsked = false
        commandSelection = desktopTestMode ? Self.testCommand : (NSEvent.modifierFlags.contains(.control) ? selectedText() : nil)
        if let sel = commandSelection { dlog("verdict=dictation_command_mode selection_chars=\(sel.count) app=\(target?.bundleIdentifier ?? "-")") }
        holdEscape(true)
        takeSerial += 1
        takeHolds(how: how)
        // A take nobody ended would hold the microphone for good.
        let limit = desktopTestMode ? Double(ProcessInfo.processInfo.environment["AMUX_DICTATION_MAX_S"] ?? "") ?? 900 : 900
        let lw = DispatchWorkItem { [weak self] in
            guard let self = self, self.running else { return }
            dlog("verdict=global_dictation_time_limit s=\(Int(limit))")
            self.finish(tooLong: true)
        }
        limitWork?.cancel(); limitWork = lw
        startedUp = ProcessInfo.processInfo.systemUptime
        watchForSilentMic(takeSerial)
        // Past the limit the words go to history, not into the app: say so while
        // there is time to finish the sentence.
        let warn = DispatchWorkItem { [weak self] in
            guard let self = self, self.running else { return }
            dlog("verdict=global_dictation_limit_near s=\(Int(limit))")
            self.bar?.say("Dictation stops in 1 minute", seconds: 6)
        }
        limitWarn?.cancel(); limitWarn = warn
        if limit > 120 { DispatchQueue.main.asyncAfter(deadline: .now() + limit - 60, execute: warn) }
        DispatchQueue.main.asyncAfter(deadline: .now() + limit, execute: lw)
        bar?.recording(true, handsFree: !held)
        chime("Tink")
        let t0 = Date()
        let h = expected
        Task { @MainActor in
            do {
                let t = try await self.newTake(h)
                t.onLevel = { [weak self] v in self?.levelsSeen += 1; self?.peak = max(self?.peak ?? 0, v); self?.bar?.level(v) }
                let early: [AVAudioPCMBuffer] = self.lock.withLock {
                    let e = self.pending
                    self.pending = []
                    for b in e { t.ingest(b) }
                    self.take = t
                    return e
                }
                let lost = self.micAt.map { Int($0.timeIntervalSince(self.pressedAt) * 1000) } ?? -1
                dlog("verdict=global_dictation_started how=\(how) setup_ms=\(Int(Date().timeIntervalSince(t0) * 1000)) mic_after_press_ms=\(lost) buffered=\(early.count) engine=\(t is RelayTake ? "server" : "device") app=\(self.target?.bundleIdentifier ?? "-")")
                if self.stopAsked { self.finish() }
            } catch {
                self.running = false
                self.holdEscape(false)
                self.limitWork?.cancel(); self.limitWarn?.cancel()
                self.stopMic()
                self.releaseHolds(why: "start_failed", globeDelay: 0.6)
                self.electronDone(why: "start_failed")
                self.bar?.recording(false)
                let why = (error as? DictationError)?.errorDescription ?? error.localizedDescription
                dlog("verdict=global_dictation_unavailable why=\(why)")
                self.bar?.say("Dictation: \(why)")
            }
        }
    }

    private func finish(tooLong: Bool = false) {
        guard running else { return }
        guard let t = take else { stopAsked = true; return }
        let stopAt = Date(), cancelled = cancelAsked
        limitWork?.cancel(); limitWarn?.cancel()
        endedUp = ProcessInfo.processInfo.systemUptime
        holdEscape(false)
        stopMic()
        releaseHolds(why: cancelled ? "cancel" : tooLong ? "time_limit" : "stop", globeDelay: 0.6)
        // Where the words go is where you are when you stop, as with Wispr Flow
        // and Athena: a take begun in one app and ended in another was refused
        // (owner, 2026-12-24: "make sure it pastes on the cursor it selected
        // wherever whatever app"). The field is read while it is still in front.
        let began = target
        if !desktopTestMode { target = inFront() }
        if began?.processIdentifier != target?.processIdentifier {
            dlog("verdict=global_dictation_target_moved from=\(began?.bundleIdentifier ?? "-") to=\(target?.bundleIdentifier ?? "-")")
            if isAmux(target) { aimPage() }
        }
        let context = cancelled || tooLong ? [:] : captureContext()
        lock.lock(); take = nil; lock.unlock()
        bar?.recording(false)
        chime("Pop")
        Task { @MainActor in
            do {
                let r = try await t.finish()
                self.running = false
                self.prepare()
                let ms = Int(stopAt.timeIntervalSince(self.pressedAt) * 1000)
                let selection = self.commandSelection
                self.commandSelection = nil
                if let sel = selection, !cancelled, !tooLong, !r.text.isEmpty, !(t is RelayTake) {
                    self.command(dictApply(r.text, self.dictionary), selection: sel, context: context, stopAt: stopAt)
                    return
                }
                if let relay = t as? RelayTake { self.relayed(r, relay, context: context, ms: ms, stopAt: stopAt, cancelled: cancelled, tooLong: tooLong); return }
                // The server's engine is OpenAI: its words are typed, Apple's
                // only when it does not answer in time.
                if self.serverFirst, !cancelled, !tooLong, r.ms >= 300, (r.audio?.count ?? 0) > 2000 {
                    self.bar?.finishing(true)
                    let into = self.target
                    self.serverWords(r, ms: ms, app: into, extra: context.isEmpty ? [:] : ["context": context]) { [weak self] heard, by in
                        guard let self = self else { return }
                        let apple = dictApply(r.text, self.dictionary)
                        let server = heard ?? ""
                        let text = server.isEmpty ? apple : server
                        self.bar?.finishing(false)
                        self.lastStopToTextMs = Int(Date().timeIntervalSince(stopAt) * 1000)
                        let words = text.split(whereSeparator: { $0 == " " || $0 == "\n" }).count
                        dlog("verdict=global_dictation_done words=\(words) ms=\(ms) stop_to_text_ms=\(self.lastStopToTextMs) by=\(server.isEmpty ? "apple" : "server") server_engine=\(by) apple_words=\(apple.split(separator: " ").count) app=\(self.target?.bundleIdentifier ?? "-")")
                        guard !text.isEmpty else {
                            self.electronDone(why: "empty")
                            self.bar?.say("Heard nothing", seconds: 1.5)
                            return
                        }
                        self.insert(text, into: into)
                        self.refreshDictionary()
                    }
                    return
                }
                guard !r.text.isEmpty else {
                    // The Mac heard no words, but a take with sound goes to the
                    // server, which transcribes it into Dictation history.
                    let keep = !cancelled && r.ms >= 800 && (r.audio?.count ?? 0) > 2000
                    dlog("verdict=global_dictation_\(cancelled ? "cancelled" : "empty") ms=\(r.ms) sent_to_server=\(keep ? 1 : 0)")
                    if keep { self.save(r, ms: ms) }
                    self.electronDone(why: "empty")
                    self.bar?.say(cancelled ? "Cancelled" : keep ? "Heard nothing here. Sent to amux to transcribe" : "Heard nothing")
                    return
                }
                let text = dictApply(r.text, self.dictionary)
                let words = text.split(whereSeparator: { $0 == " " || $0 == "\n" }).count
                if cancelled {
                    // Not typed and not stored: you threw it away. Undo does both.
                    dlog("verdict=global_dictation_cancelled words=\(words) ms=\(ms)")
                    self.electronDone(why: "cancel")
                    self.bar?.say("Cancelled \u{00B7} click to undo", seconds: 5) { [weak self] in
                        guard let self = self, !self.running else { return }
                        self.target = NSWorkspace.shared.frontmostApplication
                        let pasted = self.insert(text, into: self.target)
                        dlog("verdict=global_dictation_cancel_undone words=\(words) pasted=\(pasted ? 1 : 0)")
                        self.save(r, ms: ms)
                    }
                    return
                }
                // Past the limit you may be anywhere by now: it is kept, not typed.
                if tooLong {
                    self.electronDone(why: "time_limit")
                    self.lastText = text
                    self.bar?.say("Stopped after 15 minutes. It is in Dictation history", seconds: 8)
                    self.save(r, ms: ms)
                    return
                }
                self.deliver(r, fallback: text, context: context, ms: ms, stopAt: stopAt)
            } catch {
                self.running = false
                self.prepare()
                self.electronDone(why: "failed")
                dlog("verdict=global_dictation_failed error=\(error.localizedDescription)")
                self.bar?.say("Dictation failed")
            }
        }
    }

    /// The server hears the take, then its words go in where they were spoken.
    /// The take is on disk first, so a server that cannot be reached, or an app
    /// that quits, loses nothing: it is sent again and lands in history.
    private func relayed(_ r: DictationResult, _ t: RelayTake, context: [String: Any] = [:], ms: Int, stopAt: Date, cancelled: Bool, tooLong: Bool) {
        if cancelled {
            electronDone(why: "cancel")
            dlog("verdict=global_dictation_cancelled words=-1 ms=\(ms)")
            bar?.say("Cancelled \u{00B7} click to undo", seconds: 5) { [weak self] in
                guard let self = self, !self.running else { return }
                self.target = NSWorkspace.shared.frontmostApplication
                self.relayed(r, t, ms: ms, stopAt: Date(), cancelled: false, tooLong: false)
            }
            return
        }
        if ms < 300 || t.silent {
            electronDone(why: "empty")
            dlog("verdict=global_dictation_silent ms=\(ms) loudest_db=\(Int(t.loudestDb))")
            bar?.say(ms < 300 ? "Too short to hear" : "Heard nothing. Check the microphone in Dictation")
            return
        }
        let into = target, spokenTo = target?.processIdentifier, serial = takeSerial
        bar?.finishing(true)
        save(r, ms: ms, app: into, extra: context.isEmpty ? [:] : ["context": context]) { [weak self] stored in
            guard let self = self else { return }
            // Audio the server cannot read is over; any other missing text waits.
            let text = stored?["text"] as? String ?? ((stored?["code"] as? String) == "audio_unreadable" ? "" : nil)
            let current = serial == self.takeSerial && !self.running
            if current { self.bar?.finishing(false) }
            let wait = Int(Date().timeIntervalSince(stopAt) * 1000)
            guard let text = text else {
                self.electronDone(why: "unreachable")
                dlog("verdict=global_dictation_relay_waiting ms=\(ms) wait_ms=\(wait)")
                if current { self.bar?.say("Saved. amux will transcribe it when it is reachable", seconds: 5) }
                return
            }
            guard !text.isEmpty else {
                self.electronDone(why: "empty")
                dlog("verdict=global_dictation_empty ms=\(ms) sent_to_server=1")
                if current { self.bar?.say("Heard no words") }
                return
            }
            self.lastText = text
            self.lastStopToTextMs = wait
            // A test copy does not depend on which app the owner is using.
            let front = desktopTestMode ? (Self.testMoved ? nil : spokenTo) : NSWorkspace.shared.frontmostApplication?.processIdentifier
            let words = text.split(whereSeparator: { $0 == " " || $0 == "\n" }).count
            guard !tooLong, dictMayPasteLate(spokenTo: spokenTo, inFront: front, takeRunning: self.running) else {
                self.electronDone(why: "late")
                dlog("verdict=global_dictation_relay_kept words=\(words) wait_ms=\(wait) running=\(self.running ? 1 : 0)")
                if current { self.bar?.say("Ready \u{00B7} click to paste it here", seconds: 8) { [weak self] in self?.pasteLast() } }
                return
            }
            let pasted = self.insert(text, into: into)
            dlog("verdict=global_dictation_done words=\(words) ms=\(ms) stop_to_text_ms=\(wait) pasted=\(pasted ? 1 : 0) engine=server")
            self.refreshDictionary()
        }
    }

    /// The text goes in at the caret of the app in front: through the
    /// clipboard and ⌘V (as Athena and Wispr Flow do), then the clipboard is
    /// put back. Without Accessibility the text stays on the clipboard.
    var lastText = ""
    private(set) var lastStopToTextMs = 0

    private var pasteAsks = 0   // in the test state: a test copy never pastes, so it counts the asks
    private var offer: ClipboardOffer?
    /// How long an app has to take the words after ⌘V before the bar says it did not.
    private static let pasteWait: TimeInterval = 3
    /// `took` hears whether the app read the words from the clipboard.
    private func paste(_ text: String, took: ((Bool) -> Void)? = nil) -> Bool {
        lastText = text
        pasteAsks += 1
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
        // Handed over only when asked for, which is how the bar knows the app
        // took the words (Wispr Flow's way). Posting ⌘V says nothing by itself.
        let trusted = AXIsProcessTrusted()
        let give = ClipboardOffer(text)
        if trusted { item.setDataProvider(give, forTypes: [.string]) } else { item.setString(text, forType: .string) }
        // Clipboard managers skip these (nspasteboard.org).
        item.setData(Data(), forType: NSPasteboard.PasteboardType("org.nspasteboard.TransientType"))
        item.setData(Data(), forType: NSPasteboard.PasteboardType("org.nspasteboard.AutoGeneratedType"))
        pb.writeObjects([item])
        guard trusted else {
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
        // Put back once the app has read it (it may read twice), or when it never does.
        let postedAt = Date()
        let settle: (Bool) -> Void = { [weak self] read in
            if self?.offer === give { self?.offer = nil }
            dlog("verdict=global_dictation_paste_\(read ? "taken" : "not_taken") ms=\(Int(Date().timeIntervalSince(postedAt) * 1000))")
            if pb.changeCount == ours {
                pb.clearContents()
                pb.writeObjects(saved.map { d in
                    let it = NSPasteboardItem()
                    for (ty, v) in d { it.setData(v, forType: ty) }
                    return it
                })
            }
            took?(read)
            guard !read, let self = self, !self.running else { return }
            self.bar?.say("Nothing took the words \u{00B7} click to copy", seconds: 8) {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(text, forType: .string)
            }
        }
        offer = give
        let late = DispatchWorkItem { settle(false) }
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.pasteWait, execute: late)
        give.onRead = {
            late.cancel()
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) { settle(true) }
        }
        return true
    }

    /// A take's words, into the app it was said for. The server may take
    /// seconds: words said for one app are never typed into another you have
    /// moved to since, they wait on ⌃⌘V. The space and the capital are fitted to
    /// the text at the caret (dictJoin), which is read here and never sent.
    private var lastMoved = false
    @discardableResult
    private func insert(_ text: String, into: NSRunningApplication?) -> Bool {
        let front = NSWorkspace.shared.frontmostApplication
        let moved = desktopTestMode ? Self.testMoved : (into != nil && front?.processIdentifier != into?.processIdentifier)
        lastMoved = moved
        if moved {
            lastText = text
            dlog("verdict=global_dictation_moved from=\(into?.bundleIdentifier ?? "-")")
            bar?.say("You moved to another app. \u{2303}\u{2318}V pastes it", seconds: 8)
            electronDone(why: "moved")
            return false
        }
        // "... press enter" at the end sends it, when that is switched on.
        let (said, enter) = Self.prefs.pressEnterOn ? dictPressEnter(text) : (text, false)
        if said.isEmpty { if enter { pressReturn(into) }; electronDone(why: "enter_only"); return enter }
        // amux's own page takes the words itself: its boxes are not read or
        // pasted into through Accessibility.
        if isAmux(into), let c = pageToType() {
            typeInPage(said, c) { [weak self] in if enter { self?.pressReturn(into) } }
            return true
        }
        let j = joined(said, app: into)
        let pasted = paste(j) { [weak self] took in if took, enter { self?.pressReturn(into) } }
        lastText = said   // ⌃⌘V fits it to wherever you paste it next
        if pasted { watchEdits(of: j) } else { electronDone(why: "not_pasted") }
        return pasted
    }

    /// Return, only while the app the words went into is still in front.
    private func pressReturn(_ into: NSRunningApplication?) {
        guard !desktopTestMode, AXIsProcessTrusted(), let app = into else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == app.processIdentifier else {
                dlog("verdict=global_dictation_enter_skipped why=moved"); return
            }
            let src = CGEventSource(stateID: .combinedSessionState)
            for down in [true, false] {
                let k = CGEvent(keyboardEventSource: src, virtualKey: 36, keyDown: down)
                k?.flags = []
                k?.post(tap: .cghidEventTap)
            }
            dlog("verdict=global_dictation_enter_pressed app=\(app.bundleIdentifier ?? "-")")
        }
    }

    /// `text` fitted to what is around the caret now; unchanged when that cannot be read.
    private func joined(_ text: String, app: NSRunningApplication?) -> String {
        guard !desktopTestMode, AXIsProcessTrusted(), !dictJoinSkips(app?.bundleIdentifier ?? ""),
              let el = Self.focusedField(), let around = Self.caretText(el) else { return text }
        let lang = Self.server.language.isEmpty || Self.server.language == "auto" ? Locale.current.identifier : Self.server.language
        let out = dictJoin(text, before: around.before, after: around.after, language: lang)
        dlog("verdict=global_dictation_joined changed=\(out == text ? 0 : 1) before=\(around.before.isEmpty ? 0 : 1) after=\(around.after.isEmpty ? 0 : 1)")
        return out
    }

    /// A few characters each side of the caret. Asks for just that range, so a
    /// long document is not copied; a field that cannot say so gives nothing.
    private static func caretText(_ el: AXUIElement, keep: Int = 80) -> (before: String, after: String)? {
        AXUIElementSetMessagingTimeout(el, 0.2)
        var v: CFTypeRef?, sel = CFRange()
        guard AXUIElementCopyAttributeValue(el, kAXSelectedTextRangeAttribute as CFString, &v) == .success, let r = v,
              CFGetTypeID(r) == AXValueGetTypeID(), AXValueGetValue(r as! AXValue, .cfRange, &sel), sel.location >= 0 else { return nil }
        func text(_ from: Int, _ len: Int) -> String? {
            guard len > 0 else { return "" }
            var range = CFRange(location: from, length: len), out: CFTypeRef?
            guard let ax = AXValueCreate(.cfRange, &range),
                  AXUIElementCopyParameterizedAttributeValue(el, kAXStringForRangeParameterizedAttribute as CFString, ax, &out) == .success else { return nil }
            return out as? String
        }
        let start = max(0, sel.location - keep), end = sel.location + sel.length
        guard let before = text(start, sel.location - start) else { return nil }
        var n: CFTypeRef?
        let total = AXUIElementCopyAttributeValue(el, kAXNumberOfCharactersAttribute as CFString, &n) == .success ? (n as? Int) ?? end : end
        return (before, text(end, min(keep, max(0, total - end))) ?? "")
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
    /// The server may take 8 s to lay a take out before it stores it, and the
    /// app's calls give up after 8: those takes were sent again every 30 s.
    private static let saveTimeout: TimeInterval = 60
    private var sending = Set<String>()
    private var flushTimer: Timer?

    /// `pasted` with `cleaned`: the text /api/dictation/clean gave and the bar
    /// pasted, stored as sent with what was heard as `raw`. Otherwise the server
    /// cleans the words, and runs its final pass when its setting says so.
    /// `extra` goes with the first send only (never written to disk), and
    /// `done` hears the server's reply, or nil when it did not answer.
    @discardableResult
    private func save(_ r: DictationResult, ms: Int, app: NSRunningApplication? = nil, pasted: String? = nil, cleaned: Bool = false,
                      extra: [String: Any] = [:], done: (([String: Any]?) -> Void)? = nil) -> String {
        var body: [String: Any] = ["mime": "audio/mp4", "dur_ms": ms,
                                   "session": isAmux(app ?? target) ? (pageInfo["session"] as? String ?? "") : "", "source": "mac_global", "app": (app ?? target)?.localizedName ?? ""]
        // No words from the Mac: the server transcribes the audio itself.
        if !r.text.isEmpty { body["text"] = r.text; body["engine"] = "apple" }
        if cleaned, let p = pasted { body["text"] = p; body["raw"] = r.text; body["cleaned"] = true }
        if let a = r.audio { body["audio"] = a.base64EncodedString() }
        let clip = "m" + UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased().prefix(20)
        let dir = Self.outboxDir
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try JSONSerialization.data(withJSONObject: body).write(to: dir.appendingPathComponent(clip + ".json"), options: .atomic)
        } catch {
            // No disk: send it once from memory, as before.
            dlog("verdict=global_dictation_outbox_write_failed error=\(error.localizedDescription)")
            (NSApp.delegate as? AppDelegate)?.api("/api/dictate?clip=" + clip, method: "POST", body: body.merging(extra) { a, _ in a }, timeout: Self.saveTimeout) { obj in
                if obj == nil { dlog("verdict=global_dictation_save_failed queued=0") }
                done?(obj as? [String: Any])
            }
            return clip
        }
        send(clip, extra: extra, done: done)
        return clip
    }

    // ── The server's words (owner, 2026-12-22: GPT speech to text, "the
    // dictation should work anywhere on my Mac") ──
    // When the server's engine is OpenAI, a take's audio goes up as its
    // history save always did, and what comes back is typed: OpenAI's words with
    // the dictionary, snippets and formatting applied. One request, one clip id,
    // so it is never a second row. No answer in time (offline, slow): Apple's
    // words are typed, and the take stays queued and is saved later.

    /// The engine the server dictates with, as it last said (GET /api/transcription).
    private var serverEngine: String {
        get { UserDefaults.standard.string(forKey: "globalDictationServerEngine") ?? "" }
        set { UserDefaults.standard.set(newValue, forKey: "globalDictationServerEngine") }
    }
    /// GPT or Gemini chosen by name in the Dictation tab, and able to answer:
    /// the bar types that engine's words. Automatic and Local type Apple's.
    var serverFirst: Bool { serverEngine == "openai" || serverEngine == "gemini" }

    func refreshServerEngine() {
        (NSApp.delegate as? AppDelegate)?.api("/api/transcription") { [weak self] obj in
            guard let self = self, let o = obj as? [String: Any] else { return }
            // The choice (`engine`) counts only when it is what takes use: an
            // OpenAI choice with no key falls back, and Automatic may use
            // Gemini without anyone having chosen it.
            let chosen = o["engine"] as? String ?? ""
            let uses = ((o["dictate"] as? [String: Any])?["uses"] as? [String: Any])?["engine"] as? String ?? ""
            let e = chosen == uses ? chosen : (uses.isEmpty ? "" : "auto:" + uses)
            guard e != self.serverEngine else { return }
            self.serverEngine = e
            dlog("verdict=global_dictation_server_engine engine=\(e.isEmpty ? "-" : e) server_first=\(self.serverFirst ? 1 : 0)")
        }
    }

    /// How long a take waits for the server's words before Apple's are typed.
    static func serverWait(ms: Int) -> TimeInterval {
        let base = Double(ProcessInfo.processInfo.environment["AMUX_DICTATION_SERVER_WAIT_S"] ?? "") ?? 6
        return base + Double(max(0, ms)) / 1000 / 15
    }

    /// The take's words as the server heard them, or nil when it did not answer in time.
    private func serverWords(_ r: DictationResult, ms: Int, app: NSRunningApplication?, extra: [String: Any], done: @escaping (String?, String) -> Void) {
        var settled = false
        let wait = Self.serverWait(ms: ms)
        DispatchQueue.main.asyncAfter(deadline: .now() + wait) {
            guard !settled else { return }
            settled = true
            done(nil, "timeout")
        }
        save(r, ms: ms, app: app, extra: extra) { o in
            guard !settled else { return }
            settled = true
            done((o?["text"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), o?["engine"] as? String ?? (o == nil ? "unreachable" : "error"))
        }
    }

    /// Sends one queued take. Kept on any failure; dropped only when the
    /// server has it, or refused its audio as unreadable (a resend sends the
    /// same bytes and is refused again). `done` hears the server's reply.
    private func send(_ clip: String, extra: [String: Any] = [:], done: (([String: Any]?) -> Void)? = nil) {
        guard !sending.contains(clip) else { done?(nil); return }
        let file = Self.outboxDir.appendingPathComponent(clip + ".json")
        guard let data = try? Data(contentsOf: file), let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { done?(nil); return }
        sending.insert(clip)
        (NSApp.delegate as? AppDelegate)?.api("/api/dictate?clip=" + clip, method: "POST", body: body.merging(extra) { a, _ in a }, timeout: Self.saveTimeout) { [weak self] obj in
            let o = obj as? [String: Any]
            done?(o)
            guard let self else { return }
            self.sending.remove(clip)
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
        Self.recoverInterrupted()
        let files = ((try? FileManager.default.contentsOfDirectory(at: Self.outboxDir, includingPropertiesForKeys: [.creationDateKey])) ?? [])
            .filter { $0.pathExtension == "json" }
            .sorted { ((try? $0.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast)
                    < ((try? $1.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast) }
        if files.isEmpty { flushTimer?.invalidate(); flushTimer = nil; return }
        dlog("verdict=global_dictation_outbox_flush waiting=\(files.count)")
        for f in files { send(f.deletingPathExtension().lastPathComponent) }
    }

    /// A take cut off by a crash or a quit left its audio in DictationTakeFiles.
    /// Once per launch, before any take starts, each is filed in the outbox as a
    /// global take with no words, and the server transcribes it. A worker's take
    /// recovered this way is global: which page it was for died with the app.
    private static var recovered = false
    static func recoverInterrupted() {
        guard !recovered else { return }
        recovered = true
        let fm = FileManager.default
        // Only files untouched for a minute: a take being spoken right now writes
        // its file every few milliseconds.
        let files = ((try? fm.contentsOfDirectory(at: DictationTakeFiles.dir, includingPropertiesForKeys: [.contentModificationDateKey])) ?? [])
            .filter { $0.pathExtension == "m4a" }
            .filter { ((try? $0.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast) < Date().addingTimeInterval(-60) }
        for f in files {
            guard let audio = try? Data(contentsOf: f), audio.count > 2000 else { try? fm.removeItem(at: f); continue }
            let clip = "r" + f.deletingPathExtension().lastPathComponent.replacingOccurrences(of: "amux-dictation-", with: "")
                .replacingOccurrences(of: "-", with: "").lowercased().prefix(20)
            let body: [String: Any] = ["mime": "audio/mp4", "session": "", "source": "mac_global", "app": "recovered",
                                       "audio": audio.base64EncodedString()]
            do {
                try fm.createDirectory(at: outboxDir, withIntermediateDirectories: true)
                try JSONSerialization.data(withJSONObject: body).write(to: outboxDir.appendingPathComponent(clip + ".json"), options: .atomic)
                try? fm.removeItem(at: f)
                dlog("verdict=dictation_interrupted_take_recovered clip=\(clip) bytes=\(audio.count)")
            } catch {
                dlog("verdict=dictation_interrupted_take_not_recovered error=\(error.localizedDescription)")
            }
        }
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

/// A take's words on the clipboard, given when an app asks for them.
private final class ClipboardOffer: NSObject, NSPasteboardItemDataProvider {
    private let text: String
    private var read = false
    var onRead: (() -> Void)?
    init(_ text: String) { self.text = text }
    func pasteboard(_ pasteboard: NSPasteboard?, item: NSPasteboardItem, provideDataForType type: NSPasteboard.PasteboardType) {
        item.setString(text, forType: .string)
        DispatchQueue.main.async { [self] in
            guard !read else { return }
            read = true
            onRead?()
            onRead = nil
        }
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
    enum Shows { case idle, hover, recording, finishing, message }
    private let panel: NSPanel
    private let view: BarView
    private var zones: NSPanel?
    private(set) var place = DictBarPlace.bottom
    private var spots: DictBarSpots
    private var onID = ""          // the display it is on now
    private(set) var shows = Shows.idle {
        didSet {
            guard shows == .hover, oldValue != .hover else { return }
            // Dictate until the pointer is seen on another button: the pill
            // opens under a pointer that was only on its middle.
            over_ = .dictate
            openedAt = ProcessInfo.processInfo.systemUptime
            DispatchQueue.main.asyncAfter(deadline: .now() + Self.settle) { [weak self] in self?.pointerMoved() }
        }
    }
    private var messageWork: DispatchWorkItem?
    var onClick: (() -> Void)?
    var onCancel: (() -> Void)?
    /// Start or stop the notetaker, or the screen (GlobalDictation.record).
    var onRecord: ((DictBarButton) -> Void)?
    private var openedAt: TimeInterval = 0, recordedAt: TimeInterval = 0
    static let settle: TimeInterval = 0.2
    /// The button under the pointer, whose name shows.
    private var over_ = DictBarButton.dictate
    var overButton: DictBarButton { over_ }
    /// What is recording now, as the buttons show it.
    var recording: DictBarRecording { GlobalDictation.recordingNow() }
    /// A take that runs until it is ended shows its own ✕ and ✓; a held key needs neither.
    var handsFree = false

    /// The bar as drawn, for a test's screenshot: taken from the view, so a test
    /// copy's bar never has to appear on the owner's screen.
    func picture(to path: String) {
        guard let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { return }
        view.cacheDisplay(in: view.bounds, to: rep)
        if let d = rep.representation(using: .png, properties: [:]) { try? d.write(to: URL(fileURLWithPath: path)) }
    }

    static let gap: CGFloat = 6
    static let zoneLength: CGFloat = 240, zoneThickness: CGFloat = 44, zoneGap: CGFloat = 8

    init() {
        if let d = UserDefaults.standard.data(forKey: "dictationBarSpots"), let s = try? JSONDecoder().decode(DictBarSpots.self, from: d) {
            spots = s
        } else {
            // Before 2026-12-17 one of three docks, the same on every display.
            spots = DictBarSpots()
            spots.last.place = UserDefaults.standard.string(forKey: "dictationBarPlace") ?? DictBarPlace.bottom.rawValue
        }
        panel = floatingPanel(NSRect(x: 0, y: 0, width: 60, height: 20))
        view = BarView(frame: panel.contentView!.bounds)
        view.autoresizingMask = [.width, .height]
        panel.contentView = view
        view.bar = self
        panel.title = "amux dictation"
        panel.setAccessibilityLabel("amux dictation")
        NotificationCenter.default.addObserver(forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main) { [weak self] _ in
            guard let self = self else { return }
            // Its display may have gone, or come back.
            self.layout(animated: false, in: self.homeScreen())
        }
        if desktopTestMode && ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_VISIBLE"] != "1" {
            // A test copy's bar is laid out and drawn, never seen or clicked.
            panel.alphaValue = 0
            panel.ignoresMouseEvents = true
        }
        place = spots.spot(on: Self.id(homeScreen())).dock
    }

    func show() { layout(animated: false, in: homeScreen()); panel.orderFrontRegardless() }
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

    var vertical: Bool { place == .left || place == .right }

    /// The screen under the pointer: a take shows where you are working.
    private func screen() -> NSScreen {
        let m = pointer
        return NSScreen.screens.first(where: { NSMouseInRect(m, $0.frame, false) }) ?? NSScreen.main ?? NSScreen.screens[0]
    }
    /// A display's name that outlives a replug and a restart.
    private static func id(_ s: NSScreen) -> String {
        guard let n = s.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber,
              let u = CGDisplayCreateUUIDFromDisplayID(CGDirectDisplayID(n.uint32Value))?.takeRetainedValue() else { return s.localizedName }
        return CFUUIDCreateString(nil, u) as String
    }
    /// The display you put the bar on; until you have, the one under the pointer.
    private func homeScreen() -> NSScreen {
        let all = NSScreen.screens
        let want = spots.display(of: all.map(Self.id), fallback: Self.id(screen()))
        return all.first { Self.id($0) == want } ?? screen()
    }
    /// The display the bar is on now.
    private func current() -> NSScreen { NSScreen.screens.first { Self.id($0) == onID } ?? homeScreen() }

    var displayNumber: NSNumber? { current().deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber }

    private func put(_ pl: DictBarPlace, centre: NSPoint, in scr: NSScreen) {
        spots.put(pl, centre: centre, in: scr.visibleFrame, display: Self.id(scr))
        if let d = try? JSONEncoder().encode(spots) { UserDefaults.standard.set(d, forKey: "dictationBarSpots") }
        UserDefaults.standard.set(pl.rawValue, forKey: "dictationBarPlace")
        dlog("verdict=dictation_bar_moved place=\(pl.rawValue) displays=\(spots.displays.count)")
    }

    /// The pill's size for what it shows, before turning it upright at a side.
    private func pillSize() -> NSSize {
        switch shows {
        case .idle: return NSSize(width: 40, height: 8)
        case .hover: return dictBarButtons(vertical: false).size
        case .recording: return NSSize(width: handsFree ? 94 : 68, height: 30)
        case .finishing: return NSSize(width: 68, height: 30)
        case .message: return NSSize(width: 0, height: 0)
        }
    }

    /// Where everything goes: the panel's frame on screen and, inside it, the
    /// pill and the label beside it (a hint, or a message).
    func layout(animated: Bool, in scr: NSScreen? = nil) {
        let at = scr ?? current()
        onID = Self.id(at)
        let spot = spots.spot(on: onID)
        place = spot.dock
        let vf = at.visibleFrame
        var p = pillSize()
        if vertical { p = NSSize(width: p.height, height: p.width) }
        let label = view.labelText
        var l = NSSize.zero
        if !label.isEmpty {
            let w = view.labelString.size().width
            l = shows == .message ? NSSize(width: ceil(w) + 32, height: 40) : NSSize(width: ceil(w) + 24, height: 30)
            // Room for each button's name above it, so the bar keeps still as
            // the pointer goes from one to the next.
            if shows == .hover { l.width = hoverLabelWidth(p) }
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
        case .free:
            let f = dictBarFreeLayout(spot: spot, pill: shows == .message ? .zero : p, label: l, in: vf)
            frame = f.frame; pill = f.pill; lab = f.label
        }
        if shows == .message { pill = .zero }
        view.pillRect = pill
        labelRoom = lab
        view.labelRect = shows == .hover ? nameRect() : lab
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

    // ── The buttons under the pointer ──

    private var labelRoom = NSRect.zero

    /// The buttons, in the panel's own points; none unless they show.
    func buttonRects() -> [(button: DictBarButton, rect: NSRect)] {
        guard shows == .hover, !view.pillRect.isEmpty else { return [] }
        return dictBarButtons(vertical: vertical).rects.map { ($0.button, $0.rect.offsetBy(dx: view.pillRect.minX, dy: view.pillRect.minY)) }
    }

    private func hoverLabelWidth(_ pill: NSSize) -> CGFloat {
        let names = DictBarButton.allCases.map { ($0, ceil(view.name(of: $0).size().width) + 24) }
        if vertical { return names.map(\.1).max() ?? 0 }
        let at = Dictionary(uniqueKeysWithValues: dictBarButtons(vertical: false).rects.map { ($0.button, $0.rect.midX) })
        return 2 * ceil(names.map { abs((at[$0.0] ?? 0) - pill.width / 2) + $0.1 / 2 }.max() ?? 0)
    }

    /// The name of the button under the pointer, beside that button.
    private func nameRect() -> NSRect {
        guard labelRoom.width > 0, let b = buttonRects().first(where: { $0.button == over_ })?.rect else { return labelRoom }
        let w = min(labelRoom.width, ceil(view.labelString.size().width) + 24)
        if vertical { return NSRect(x: place == .left ? labelRoom.minX : labelRoom.maxX - w, y: round(b.midY - labelRoom.height / 2), width: w, height: labelRoom.height) }
        return NSRect(x: round(max(labelRoom.minX, min(b.midX - w / 2, labelRoom.maxX - w))), y: labelRoom.minY, width: w, height: labelRoom.height)
    }

    private func button(at m: NSPoint) -> DictBarButton? {
        let p = NSPoint(x: m.x - panel.frame.minX, y: m.y - panel.frame.minY)
        return buttonRects().first { $0.rect.contains(p) }?.button
    }

    func pointerMoved() {
        guard shows == .hover, !dragging, ProcessInfo.processInfo.systemUptime - openedAt >= Self.settle - 0.02,
              let b = button(at: pointer), b != over_ else { return }
        over_ = b
        view.labelRect = nameRect()
        view.needsDisplay = true
    }

    /// A recording began, ended or got its picture: the buttons say so, and the
    /// resting pill carries a red dot while one runs.
    func recordingChanged() {
        if shows == .hover { layout(animated: false) } else { view.needsDisplay = true }
    }

    /// A press on `b`, as the pointer or the menu makes it.
    func press(_ b: DictBarButton) {
        guard b != .dictate else { onClick?(); return }
        // The second half of a double click must not stop what the first began.
        // Counted from when the first was done: on a busy Mac a recording can
        // take longer to start than the click that waits behind it.
        guard ProcessInfo.processInfo.systemUptime - recordedAt > 0.7 else { return }
        onRecord?(b)
        recordedAt = ProcessInfo.processInfo.systemUptime
    }

    func testPress(_ b: DictBarButton) {
        hover(true)
        guard let r = buttonRects().first(where: { $0.button == b })?.rect else { return }
        openedAt = 0
        testPointer = NSPoint(x: panel.frame.minX + r.midX, y: panel.frame.minY + r.midY)
        pointerMoved(); pressed(); released()
        testPointer = nil
    }
    func testOver(_ b: DictBarButton) {
        hover(true)
        guard let r = buttonRects().first(where: { $0.button == b })?.rect else { return }
        openedAt = 0
        testPointer = NSPoint(x: panel.frame.minX + r.midX, y: panel.frame.minY + r.midY)
        pointerMoved()
        testPointer = nil
    }

    // ── States ──

    func setShows(_ s: Shows) {
        guard shows != s else { return }
        shows = s
        layout(animated: true)
    }

    func hover(_ on: Bool) {
        if shows == .recording || shows == .finishing || shows == .message { return }
        setShows(on ? .hover : .idle)
    }

    /// The server is hearing the take: the pill turns instead of vanishing, so
    /// the wait is seen.
    func finishing(_ on: Bool) {
        spin?.invalidate(); spin = nil
        guard on else {
            if shows == .finishing { setShows(view.mouseInside ? .hover : .idle); if UserDefaults.standard.bool(forKey: "dictationBarHidden") { hide() } }
            return
        }
        messageWork?.cancel(); view.message = ""
        if !panel.isVisible { panel.orderFrontRegardless() }
        setShows(.finishing)
        spin = Timer.scheduledTimer(withTimeInterval: 0.09, repeats: true) { [weak self] _ in
            guard let self = self, self.shows == .finishing else { return }
            self.view.turn += 1
            self.view.needsDisplay = true
        }
    }
    private var spin: Timer?
    private var taking = false      // a take is on, whatever the bar shows

    /// A held take became hands-free, so it needs its own way out: ✕ and ✓.
    func staysOpen() {
        guard taking, !handsFree else { return }
        handsFree = true
        guard shows == .recording else { return }
        layout(animated: true)
        view.needsDisplay = true
    }

    func recording(_ on: Bool, handsFree: Bool = false) {
        messageWork?.cancel()
        view.message = ""
        self.handsFree = on && handsFree
        taking = on
        if on {
            finishing(false)
            view.levels = Array(repeating: 0, count: 5)
            if !panel.isVisible { panel.orderFrontRegardless() }
            layout(animated: false, in: screen())
            setShows(.recording)
        } else {
            // Back to where it lives, if the take showed on another display.
            let away = !spots.home.isEmpty && onID != spots.home
            if away { onID = "" }
            setShows(view.mouseInside && !away ? .hover : .idle)
            if UserDefaults.standard.bool(forKey: "dictationBarHidden") { hide() }
        }
    }

    func level(_ v: Double) {
        guard shows == .recording else { return }
        // Newest in the middle, moving outwards both ways.
        view.levels = [CGFloat(v)] + view.levels.dropLast()
        view.needsDisplay = true
    }

    /// Takes a message down now (one that was waiting on an answer that came).
    func unsay() {
        guard shows == .message else { return }
        messageWork?.cancel()
        messageAction = nil
        view.message = ""
        shows = view.mouseInside ? .hover : .idle
        layout(animated: true)
        if UserDefaults.standard.bool(forKey: "dictationBarHidden") { hide() }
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
            // A word during a take (the time limit is near) gives way to the take again.
            if self.taking { self.setShows(.recording); return }
            self.shows = self.view.mouseInside ? .hover : .idle
            self.layout(animated: true)
            if UserDefaults.standard.bool(forKey: "dictationBarHidden") { self.hide() }
        }
        messageWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds, execute: w)
    }

    // ── Dragging: the bar follows the pointer 1:1 and stays where you let go.
    // The three drop zones show, and letting go on one docks it there. ──

    private var dragFrom = NSPoint.zero, dragOrigin = NSPoint.zero
    private(set) var dragging = false
    private var over = DictBarPlace.free

    func pressed() {
        dragFrom = pointer
        dragOrigin = panel.frame.origin
        dragging = false
        // Just opened: whatever is under the pointer was not there when the
        // hand set off, so it is Dictate. In a gap or on the name: the one named.
        let fresh = ProcessInfo.processInfo.systemUptime - openedAt < Self.settle
        pressing = shows != .hover || fresh ? .dictate : button(at: dragFrom) ?? over_
    }
    private var pressing = DictBarButton.dictate

    func dragged() {
        let m = pointer
        let dx = m.x - dragFrom.x, dy = m.y - dragFrom.y
        if !dragging {
            guard hypot(dx, dy) > 3 else { return }
            dragging = true
            // Mid-take it moves as it is, still listening.
            if shows != .idle && shows != .recording && shows != .finishing { shows = .idle; layout(animated: false) ; dragOrigin = NSPoint(x: m.x - panel.frame.width / 2, y: m.y - panel.frame.height / 2); dragFrom = m }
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
        if !dragging {
            if shows == .finishing { return }
            if shows == .recording, handsFree, view.cancelRect.contains(NSPoint(x: pointer.x - panel.frame.minX, y: pointer.y - panel.frame.minY)) { onCancel?(); return }
            press(pressing); return
        }
        dragging = false
        let scr = screen()
        let pill = view.pillRect.offsetBy(dx: panel.frame.minX, dy: panel.frame.minY)
        put(over, centre: NSPoint(x: pill.midX, y: pill.midY), in: scr)
        zones?.orderOut(nil)
        zones = nil
        if shows != .recording && shows != .finishing { shows = view.mouseInside ? .hover : .idle }
        layout(animated: true, in: scr)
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
        if panel.alphaValue == 0 { p.contentView?.isHidden = true }   // a test copy's, unseen
        zones = p
    }

    private func updateZones(at m: NSPoint) {
        guard let z = zones, let zv = z.contentView as? ZonesView else { return }
        // The pointer moved to another display: the zones follow it.
        let vf = screen().visibleFrame
        if z.frame != vf { z.setFrame(vf, display: false); zv.zones = zoneRects(vf) }
        let local = NSPoint(x: m.x - vf.minX, y: m.y - vf.minY)
        // Docks only when you are on a zone (with a little slack around it).
        over = zv.zones.first { $0.1.insetBy(dx: -10, dy: -10).contains(local) }?.0 ?? .free
        if zv.hot != over { zv.hot = over; zv.needsDisplay = true }
    }

    func menu() -> NSMenu {
        let m = NSMenu()
        if shows == .idle || shows == .hover {
            let r = recording
            for (b, t) in [(DictBarButton.notes, r.notes.label), (.screen, r.screen.label)] {
                let it = NSMenuItem(title: t, action: #selector(BarView.recordFromMenu(_:)), keyEquivalent: "")
                it.representedObject = b.rawValue
                it.target = view
                m.addItem(it)
            }
            m.addItem(.separator())
        }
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
        let scr = current()
        put(pl, centre: NSPoint(x: panel.frame.midX, y: panel.frame.midY), in: scr)
        layout(animated: true, in: scr)
    }

    func setHidden(_ h: Bool) {
        UserDefaults.standard.set(h, forKey: "dictationBarHidden")
        if h { hide() } else { show() }
    }
}

// The bar sits over any app, so it is black on every wallpaper and in both
// themes, with the blue accent only where you can drop it (owner, 2026-12-23:
// mirror Athena's bar).
private enum DictBarColor {
    static let ink = NSColor(srgbRed: 0, green: 0, blue: 0, alpha: 1)
    static let line = NSColor(srgbRed: 48/255, green: 48/255, blue: 48/255, alpha: 1)
    static let restLine = NSColor(srgbRed: 163/255, green: 163/255, blue: 163/255, alpha: 0.7)
    static let raised = NSColor(srgbRed: 48/255, green: 48/255, blue: 47/255, alpha: 1)
    static let raisedLine = NSColor(srgbRed: 91/255, green: 91/255, blue: 89/255, alpha: 1)
    static let cancel = NSColor(srgbRed: 77/255, green: 74/255, blue: 67/255, alpha: 1)
    static let quiet = NSColor(srgbRed: 102/255, green: 102/255, blue: 102/255, alpha: 1)
    static let text = NSColor(srgbRed: 1, green: 1, blue: 1, alpha: 1)
    static let lit = NSColor(srgbRed: 61/255, green: 61/255, blue: 59/255, alpha: 1)
    static let red = NSColor(srgbRed: 239/255, green: 68/255, blue: 68/255, alpha: 1)
    static let accent = NSColor(srgbRed: 67/255, green: 110/255, blue: 229/255, alpha: 1)   // #436EE5
}

private final class ZonesView: NSView {
    var zones: [(DictBarPlace, NSRect)] = []
    var hot: DictBarPlace?
    override func draw(_ dirty: NSRect) {
        for (pl, r) in zones {
            let p = NSBezierPath(roundedRect: r, xRadius: min(r.width, r.height) / 2, yRadius: min(r.width, r.height) / 2)
            (pl == hot ? DictBarColor.accent.withAlphaComponent(0.3) : DictBarColor.ink.withAlphaComponent(0.25)).setFill()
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
    var levels: [CGFloat] = Array(repeating: 0, count: 5)
    var turn = 0
    var message = ""
    private(set) var mouseInside = false
    private var hoverWork: DispatchWorkItem?

    var labelText: String {
        guard let b = bar else { return "" }
        if b.shows == .message { return message }
        return b.shows == .hover ? name(of: b.overButton).string : ""
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.mouseEnteredAndExited, .mouseMoved, .activeAlways, .inVisibleRect], owner: self))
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
    override func mouseMoved(with e: NSEvent) { bar?.pointerMoved() }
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
    @objc func recordFromMenu(_ it: NSMenuItem) {
        if let s = it.representedObject as? String, let b = DictBarButton(rawValue: s) { bar?.press(b) }
    }
    @objc func toggleHidden(_ it: NSMenuItem) { bar?.setHidden(it.state != .on) }

    // A click on a clear part of the panel goes to the app beneath.
    override func hitTest(_ p: NSPoint) -> NSView? {
        let local = convert(p, from: superview)
        return pillRect.contains(local) || labelRect.contains(local) ? self : nil
    }

    /// The words beside or in place of the pill, as drawn: the key is bold.
    var labelString: NSAttributedString {
        if let b = bar, b.shows == .hover { return name(of: b.overButton) }
        return words(labelText)
    }
    func name(of b: DictBarButton) -> NSAttributedString {
        let r = GlobalDictation.recordingNow()
        switch b {
        case .notes: return words(r.notes.label)
        case .dictate: return words(GlobalDictation.shared.fnHint.text, key: GlobalDictation.shared.fnHint.key)
        case .screen: return words(r.screen.label)
        }
    }
    private func words(_ t: String, key: String = "") -> NSAttributedString {
        let message = bar?.shows == .message
        let size: CGFloat = message ? 13 : 14
        let a = NSMutableAttributedString(string: t, attributes: [.font: NSFont.systemFont(ofSize: size, weight: .regular), .foregroundColor: DictBarColor.text])
        if !key.isEmpty, let r = t.range(of: key, options: .backwards) {
            a.addAttribute(.font, value: NSFont.systemFont(ofSize: size, weight: .semibold), range: NSRange(r, in: t))
        }
        return a
    }

    /// The ✕ of a hands-free take, in the panel's own points.
    var cancelRect: NSRect {
        guard let b = bar, b.shows == .recording, b.handsFree else { return .zero }
        return b.vertical ? NSRect(x: pillRect.minX, y: pillRect.maxY - 28, width: pillRect.width, height: 28)
                          : NSRect(x: pillRect.minX, y: pillRect.minY, width: 28, height: pillRect.height)
    }

    // The bar's look: black, quiet and small. At rest a thin translucent
    // capsule (a red dot in it while amux records); under the pointer three
    // buttons, Notetaker, Dictate and Record Screen, each named; in a take
    // white level bars that grow from the middle, with ✕ and ✓ when it runs
    // hands-free; while the words come back, a turning ring.
    override func draw(_ dirty: NSRect) {
        guard let b = bar else { return }
        if !labelRect.isEmpty { drawLabel() }
        guard !pillRect.isEmpty else { return }
        if b.shows == .hover { drawButtons(b); return }
        let r = pillRect.insetBy(dx: 0.5, dy: 0.5)
        let rad = min(r.width, r.height) / 2
        let pill = NSBezierPath(roundedRect: r, xRadius: rad, yRadius: rad)
        switch b.shows {
        case .idle: DictBarColor.ink.withAlphaComponent(0.5).setFill(); pill.fill(); DictBarColor.restLine.setStroke()
        default: DictBarColor.ink.setFill(); pill.fill(); DictBarColor.line.setStroke()
        }
        pill.lineWidth = 1
        pill.stroke()
        switch b.shows {
        case .idle:
            guard b.recording.any else { break }
            DictBarColor.red.setFill()
            NSBezierPath(ovalIn: NSRect(x: r.midX - 2.5, y: r.midY - 2.5, width: 5, height: 5)).fill()
        case .message, .hover: break
        case .recording: drawRecording(in: r, vertical: b.vertical, handsFree: b.handsFree)
        case .finishing: drawFinishing(in: r)
        }
    }

    private func drawButtons(_ b: DictationBar) {
        let now = b.recording
        for (which, rect) in b.buttonRects() {
            let r = rect.insetBy(dx: 0.5, dy: 0.5), rad = min(r.width, r.height) / 2, c = NSPoint(x: r.midX, y: r.midY)
            let p = NSBezierPath(roundedRect: r, xRadius: rad, yRadius: rad)
            (which == b.overButton ? DictBarColor.lit : DictBarColor.raised).setFill(); p.fill()
            DictBarColor.raisedLine.setStroke(); p.lineWidth = 1; p.stroke()
            if which != .dictate, which == .notes ? now.notes.on : now.screen.on {
                DictBarColor.red.setFill()
                NSBezierPath(roundedRect: NSRect(x: c.x - 5.5, y: c.y - 5.5, width: 11, height: 11), xRadius: 2, yRadius: 2).fill()
                continue
            }
            switch which {
            case .dictate: symbol("mic.fill", 14, .semibold, DictBarColor.text, at: c)
            case .screen: symbol("display", 13, .semibold, DictBarColor.text, at: c)
            case .notes:
                DictBarColor.text.withAlphaComponent(0.85).setStroke()
                let ring = NSBezierPath(ovalIn: NSRect(x: c.x - 6.25, y: c.y - 6.25, width: 12.5, height: 12.5))
                ring.lineWidth = 1.5; ring.stroke()
                DictBarColor.text.setFill()
                NSBezierPath(ovalIn: NSRect(x: c.x - 3, y: c.y - 3, width: 6, height: 6)).fill()
            }
        }
    }

    private func drawLabel() {
        let r = labelRect.insetBy(dx: 0.5, dy: 0.5)
        let p = NSBezierPath(roundedRect: r, xRadius: r.height / 2, yRadius: r.height / 2)
        DictBarColor.ink.withAlphaComponent(0.92).setFill()
        p.fill()
        DictBarColor.line.setStroke(); p.lineWidth = 1; p.stroke()
        let t = labelString, s = t.size()
        t.draw(at: NSPoint(x: r.midX - s.width / 2, y: r.midY - s.height / 2))
    }

    private func symbol(_ name: String, _ size: CGFloat, _ weight: NSFont.Weight, _ color: NSColor, at c: NSPoint) {
        let cfg = NSImage.SymbolConfiguration(pointSize: size, weight: weight)
        guard let img = NSImage(systemSymbolName: name, accessibilityDescription: nil)?.withSymbolConfiguration(cfg) else { return }
        let tinted = NSImage(size: img.size, flipped: false) { rect in
            img.draw(in: rect); color.set(); rect.fill(using: .sourceAtop); return true
        }
        tinted.draw(in: NSRect(x: c.x - img.size.width / 2, y: c.y - img.size.height / 2, width: img.size.width, height: img.size.height))
    }

    private func drawRecording(in r: NSRect, vertical: Bool, handsFree: Bool) {
        // Ten bars, the newest level in the middle, softer towards the ends.
        let fall: [CGFloat] = [1, 0.9, 0.78, 0.64, 0.5], thick: CGFloat = 2, step: CGFloat = 4
        for i in 0..<10 {
            let from = i < 5 ? 4 - i : i - 5
            let v = levels.indices.contains(from) ? max(0, min(1, levels[from])) : 0
            let len = round(2 + v * 16 * fall[from])
            (len > 2 ? DictBarColor.text : DictBarColor.quiet).setFill()
            let along = (CGFloat(i) - 4.5) * step
            let bar = vertical ? NSRect(x: r.midX - len / 2, y: r.midY - along - thick / 2, width: len, height: thick)
                               : NSRect(x: r.midX + along - thick / 2, y: r.midY - len / 2, width: thick, height: len)
            NSBezierPath(roundedRect: bar, xRadius: 1, yRadius: 1).fill()
        }
        guard handsFree else { return }
        let off: CGFloat = 15
        let x = vertical ? NSPoint(x: r.midX, y: r.maxY - off) : NSPoint(x: r.minX + off, y: r.midY)
        let ok = vertical ? NSPoint(x: r.midX, y: r.minY + off) : NSPoint(x: r.maxX - off, y: r.midY)
        func disc(_ c: NSPoint, _ color: NSColor) { color.setFill(); NSBezierPath(ovalIn: NSRect(x: c.x - 9, y: c.y - 9, width: 18, height: 18)).fill() }
        disc(x, DictBarColor.cancel); symbol("xmark", 8, .heavy, DictBarColor.text, at: x)
        disc(ok, DictBarColor.text); symbol("checkmark", 8, .heavy, DictBarColor.ink, at: ok)
    }

    private func drawFinishing(in r: NSRect) {
        for i in 0..<8 {
            let a = CGFloat(i) * .pi / 4, age = (turn - i) % 8
            DictBarColor.text.withAlphaComponent(1 - CGFloat(age < 0 ? age + 8 : age) * 0.11).setFill()
            NSBezierPath(ovalIn: NSRect(x: r.midX + cos(-a) * 7 - 1.25, y: r.midY + sin(-a) * 7 - 1.25, width: 2.5, height: 2.5)).fill()
        }
    }
}

extension GlobalDictation {
    /// What hovering the bar says: how to dictate from here.
    /// `key` is the part drawn bold.
    var fnHint: (text: String, key: String) {
        let k = GlobalDictation.prefs.hold
        if k == .fn, let who = fnOwnerName { return ("Click to dictate (fn is \(who)'s)", "") }
        return ("Dictate  \(k.short)", k.short)
    }
    fileprivate var fnOwnerName: String? {
        if desktopTestMode { return nil }
        if !NSRunningApplication.runningApplications(withBundleIdentifier: "com.electron.wispr-flow").isEmpty { return "Wispr Flow" }
        if !NSRunningApplication.runningApplications(withBundleIdentifier: "com.athenaintel.desktop").isEmpty,
           UserDefaults.standard.object(forKey: "globalDictationYieldToAthena") as? Bool ?? true { return "Athena" }
        return nil
    }
    /// fn left to another dictation app was silent: held fn, amux did nothing,
    /// and nothing said why. The bar says it, and one click settles it.
    fileprivate func sayFnOwner(_ who: String) {
        let last = UserDefaults.standard.double(forKey: "globalDictationFnToldAt")
        guard Date().timeIntervalSince1970 - last > 86_400 else { return }
        UserDefaults.standard.set(Date().timeIntervalSince1970, forKey: "globalDictationFnToldAt")
        bar?.say("\(who) has fn. Click to dictate with right \u{2325} here", seconds: 8) { [weak self] in
            self?.setMacSetting("holdKey", DictHoldKey.rightOption.rawValue)
            self?.bar?.say("Hold right \u{2325} to dictate")
        }
    }
}

// ── The bar's recording buttons ──
//
// The same recorder as the menu bar, the call pill and the Record tab: these
// only start and stop it. Verdict: dictation_bar_record act= ok= why=.
/// The recording that began as Record Screen, by id: stopping the screen then
/// stops all of it. Any other recording only loses its picture.
var screenLedRecording = ""

extension GlobalDictation {
    static func recordingNow() -> DictBarRecording {
        let r = NativeRecorder.shared
        var only = false, filming = false
        if #available(macOS 13.0, *) { only = ScreenRecorder.shared.isActive; filming = r.filming }
        return DictBarRecording(active: r.isActive, filming: filming, screenLed: !screenLedRecording.isEmpty && screenLedRecording == r.status()["id"] as? String, screenOnly: only)
    }

    fileprivate func record(_ b: DictBarButton) {
        guard let app = NSApp.delegate as? AppDelegate else { return }
        let r = NativeRecorder.shared, now = Self.recordingNow(), act = b == .notes ? now.notes.act : now.screen.act
        func said(_ why: String?) {
            dlog("verdict=dictation_bar_record act=\(act.rawValue) ok=\(why == nil ? 1 : 0) why=\((why ?? "-").replacingOccurrences(of: " ", with: "_"))")
            if let w = why { bar?.say(w, seconds: 6) }
        }
        if act == .startScreen || act == .addScreen {
            guard #available(macOS 13.0, *) else { said("Recording the screen needs macOS 13 or later"); return }
            // Asked first: without it there would be a recording with no picture.
            if !desktopTestMode, !CGPreflightScreenCaptureAccess() {
                CGRequestScreenCaptureAccess()
                said("Allow Screen Recording for amux in System Settings, then press again")
                return
            }
        }
        switch act {
        case .startNotes:
            r.lastError = nil
            app.startMeeting(video: false)
            said(r.isActive ? nil : r.lastError ?? "The recording did not start")
        case .startScreen, .addScreen:
            // The display the bar is on is the one you are pointing at.
            var d: [String: Any] = ["mode": "display"]
            if let n = bar?.displayNumber { d["display"] = n }
            r.lastError = nil
            if act == .addScreen { app.addPicture(d) } else { app.startWithPicture(d, sources: app.recorderSources) }
            app.recorderChanged()
            said(r.isActive ? r.lastError : r.lastError ?? "The recording did not start")
        case .dropScreen:
            app.dropPicture(nil)
            app.recorderChanged()
            said(nil)
        case .stop:
            app.stopRecording(why: "dictation_bar")
            said(nil)
        case .stopScreenOnly:
            app.stopScreenRecording(nil)
            said(nil)
        }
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
        case "double":
            // 🌐🌐 as a hand presses it: two presses of `ms` each (a slow
            // second tap is the case that used to end the take), `gap` apart.
            // Each carries the time the key moved, as an NSEvent does, so a
            // busy test copy measures the presses, not its own lag.
            let ms = (Double(v("ms") ?? "") ?? 80) / 1000, gap = (Double(v("gap") ?? "") ?? 150) / 1000
            let t0 = ProcessInfo.processInfo.systemUptime
            globeChanged(down: true, at: t0)
            DispatchQueue.main.asyncAfter(deadline: .now() + ms) { [weak self] in
                self?.globeChanged(down: false, at: t0 + ms)
                DispatchQueue.main.asyncAfter(deadline: .now() + gap) {
                    self?.globeChanged(down: true, at: t0 + ms + gap)
                    DispatchQueue.main.asyncAfter(deadline: .now() + ms) { self?.globeChanged(down: false, at: t0 + 2 * ms + gap) }
                }
            }
        case "fix":
            // The correction rules on (dictated, before, after): what would be learned.
            let c = dictCorrections(dictated: v("d") ?? "", before: v("b") ?? "", after: v("a") ?? "")
            if let n = v("now") { lastText = dictRewritten(before: v("b") ?? "", now: n) ? "rewrite" : "edit"; break }
            lastText = c.isEmpty ? "none" : c.map { dictTaught(from: $0.0, to: $0.1) ? "\($0.0)->\($0.1)" : "untaught:\($0.0)->\($0.1)" }.joined(separator: "; ")
        case "click": bar?.onClick?()
        case "press": bar?.pressed(); bar?.released()   // a real click on the bar: Undo, or start and stop
        case "button": if let b = DictBarButton(rawValue: v("b") ?? "") { for _ in 0..<(Int(v("times") ?? "") ?? 1) { bar?.testPress(b) } }   // the pointer goes there and clicks
        case "over": if let b = DictBarButton(rawValue: v("b") ?? "") { bar?.testOver(b) }
        case "quick": bar?.hover(false); bar?.hover(true); bar?.pressed(); bar?.released()   // clicked before the buttons were seen
        case "esc": cancel()
        case "paste-last": pasteLast()
        case "dict": refreshDictionary()
        case "key":
            // A flagsChanged from another app: keyCode and modifier flags as numbers.
            holdKeyEvent(keyCode: UInt16(v("code") ?? "") ?? 0, flags: UInt(v("flags") ?? "") ?? 0)
        case "toggle": toggleKey()
        case "amux": Self.testAmuxFront = v("on") != "0"
        case "moved": Self.testMoved = v("on") != "0"
        case "command": Self.testCommand = v("on") == "0" ? nil : (v("selection") ?? "")
        case "picture": if let p = v("path") { bar?.picture(to: p) }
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
        let rec = b.recording
        let st: [String: Any] = ["notes": ["label": rec.notes.label, "on": rec.notes.on], "screen": ["label": rec.screen.label, "on": rec.screen.on],
                                 "recording": NativeRecorder.shared.isActive, "filming": NativeRecorder.shared.filming, "recording_id": NativeRecorder.shared.status()["id"] ?? "",
                                 "over": b.overButton.rawValue, "buttons": b.buttonRects().map { [$0.button.rawValue, NSStringFromRect($0.rect)] },
                                 "shows": "\(b.shows)", "place": b.place.rawValue, "frame": NSStringFromRect(b.frame),
                                 "visible": b.visible, "running": running, "text": lastText,
                                 "stop_to_text_ms": lastStopToTextMs, "paste_asks": pasteAsks, "label": b.label, "dictionary": dictionary.count,
                                 "hold_key": Self.prefs.holdKey, "toggle_key": Self.prefs.toggleChord, "chord_note": Self.chordNote,
                                 "mute_output": Self.prefs.muteOutput, "restore": (try? JSONSerialization.jsonObject(with: JSONEncoder().encode(Self.restoreStore.value))) ?? [:]]
        if let d = try? JSONSerialization.data(withJSONObject: st) { try? d.write(to: URL(fileURLWithPath: path + ".dictbar")) }
    }
}

// ── Learning from corrections in any app (owner, 2026-12-12: do what Wispr
// Flow does). After a paste, the field it went into is read through
// Accessibility for 60 s. A fix of a dictated word is learned when the text
// SETTLES: Return (a new line, or a chat field emptied by its send, read from
// the last text seen), focus leaving the field (Tab or a click away), or the
// next dictation. Never on a pause: a timer learned half-typed words in Wispr
// Flow and TypeWhisper. Each word must pass dictTaught and the server's meta model. A password field is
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
                dlog("verdict=global_dictation_edit_watch_unavailable electron=\(GlobalDictation.restoreStore.value.electron.isEmpty ? 0 : 1)")
                GlobalDictation.shared.electronDone(why: "no_field")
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
        // The next take's watch reads the same app: it keeps the text exposed.
        if why != "next_dictation" { electronDone(why: "watch_" + why) }
    }

    /// The text has settled at `w.last`: learn what was fixed, then stop.
    private func settle(_ w: (el: AXUIElement, dictated: String, base: String, until: Date, last: String), why: String) {
        endWatch(why)
        let now = w.last
        guard now != w.base else { return }
        // A big edit used to end the watch. Its small swaps are still
        // mishearings, and dictTaught keeps a rewritten sentence from teaching
        // anything (as the page does since 2026-12-16).
        let fixes = dictCorrections(dictated: w.dictated, before: w.base, after: now).filter { dictTaught(from: $0.0, to: $0.1) }
        dlog("verdict=global_dictation_edit_settled rewrite=\(dictRewritten(before: w.base, now: now) ? 1 : 0) taught=\(fixes.count)")
        for f in fixes.prefix(3) { learn(from: f.0, to: f.1) }
    }

    fileprivate func watchTick() {
        guard var w = GlobalDictation.watch else { return endWatch("none") }
        if Date() > w.until { return endWatch("timeout") }   // unsettled: nothing is learned
        // Focus left the field (Tab, a click elsewhere, another app).
        if let f = GlobalDictation.focusedField(), !CFEqual(f, w.el) { return settle(w, why: "focus") }
        guard let now = GlobalDictation.axValue(w.el) else { return settle(w, why: "field_gone") }
        // A chat field emptied by its send: Return, read from the last text seen.
        if now.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return settle(w, why: "sent") }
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
                    self?.refreshDictionary()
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
            self.refreshDictionary()
            self.bar?.say("Learned \u{201C}\(to)\u{201D} \u{00B7} click to undo", seconds: 6) { [weak self] in
                self?.declined.append(key)
                if var l = self?.learnLog, !l.isEmpty { l[l.count - 1] = 1; self?.learnLog = l }
                guard !id.isEmpty else { return }
                app.api("/api/dictation/dict/" + id, method: "DELETE") { r in
                    dlog("verdict=global_dictation_learn_\(r == nil ? "undo_failed" : "undone")")
                    self?.refreshDictionary()
                    self?.bar?.say(r == nil ? "Could not undo" : "Removed \u{201C}\(to)\u{201D}")
                }
            }
        }
    }
}

// ── This Mac's dictation settings (Settings > This Mac > Dictation in any app) ──
// The hold key (🌐, Right ⌥ or Right ⌘), a shortcut that starts and stops a
// take, and muting other sound while one runs (Athena research items 6 and 7).
// Kept beside the app's config: <config>-dictation.json.
// Logs: verdict=global_dictation_setting / _toggle_key / _toggle_key_refused.
extension GlobalDictation {
    private static func siblingURL(_ suffix: String) -> URL {
        configURL.deletingLastPathComponent().appendingPathComponent(configURL.deletingPathExtension().lastPathComponent + suffix)
    }
    static var prefs: DictMacPrefs {
        get { (try? Data(contentsOf: siblingURL("-dictation.json"))).flatMap { try? JSONDecoder().decode(DictMacPrefs.self, from: $0) } ?? DictMacPrefs() }
        set { try? JSONEncoder().encode(newValue).write(to: siblingURL("-dictation.json"), options: .atomic) }
    }
    /// Why the last shortcut asked for was refused, "" when it was not.
    static var chordNote = ""

    /// What the This Mac tab draws (amux-settings.swift macSettingsState).
    func macSettings() -> [String: Any] {
        let p = Self.prefs
        return ["holdKey": p.holdKey, "holdKeys": DictHoldKey.allCases.map { ["id": $0.rawValue, "label": $0.label] },
                "toggleChord": p.toggleChord, "toggleShown": DictChord(p.toggleChord)?.symbols ?? "",
                "chordNote": Self.chordNote, "muteOutput": p.muteOutput, "fnOwner": fnOwnerName ?? "",
                "pressEnter": p.pressEnterOn,
                // The page's Hotkeys rule "Globe Globe" sets it (app.js _hkSyncMac).
                "doubleTap": p.doubleTapOn,
                // macOS's own 🌐 action is held off while double tap is on (syncStandingGlobe).
                "globeHeld": standingGlobe,
                // macOS starts its own dictation on 🌐🌐 when Keyboard > "Press 🌐 key to" is Start Dictation.
                "macDictation": p.hold == .fn && UserDefaults(suiteName: "com.apple.HIToolbox")?.integer(forKey: "AppleFnUsageType") == 3]
    }

    /// One change from Settings (amux-settings.swift settingsAction "dictation").
    func setMacSetting(_ name: String, _ value: Any?) {
        var p = Self.prefs
        switch name {
        case "holdKey":
            guard let k = DictHoldKey(rawValue: value as? String ?? "") else { return }
            p.holdKey = k.rawValue
        case "muteOutput": p.muteOutput = value as? Bool ?? false
        case "pressEnter": p.pressEnter = value as? Bool ?? false
        case "doubleTap":
            guard let on = value as? Bool else { return }
            if p.doubleTap == on { return }   // every page load tells it; only a change is saved
            p.doubleTap = on
        case "toggleChord":
            let text = (value as? String ?? "").trimmingCharacters(in: .whitespaces)
            if text.isEmpty { p.toggleChord = ""; Self.chordNote = "" }
            else if let c = DictChord(text) {
                if let why = chordConflict(c) { Self.chordNote = why; dlog("verdict=global_dictation_toggle_key_refused chord=\(c.text) why=conflict"); return }
                let was = p.toggleChord
                p.toggleChord = c.text
                Self.prefs = p
                if let why = applyChord() { p.toggleChord = was; Self.prefs = p; _ = applyChord(); Self.chordNote = why; return }
                Self.chordNote = ""
            } else {
                Self.chordNote = "That key needs ⌃, ⌥ or ⌘ with it"
                dlog("verdict=global_dictation_toggle_key_refused chord=\(text.prefix(40)) why=no_modifier")
                return
            }
        default: dlog("verdict=global_dictation_setting_unknown name=\(name)"); return
        }
        Self.prefs = p
        if name == "toggleChord" { _ = applyChord() }
        if name == "holdKey" { bar?.layout(animated: false) }
        if name == "holdKey" || name == "doubleTap" { syncStandingGlobe() }
        dlog("verdict=global_dictation_setting name=\(name) hold_key=\(p.holdKey) toggle_key=\(p.toggleChord.isEmpty ? "-" : p.toggleChord) mute_output=\(p.muteOutput ? 1 : 0) double_tap=\(p.doubleTapOn ? 1 : 0)")
    }

    /// Why `c` cannot be the shortcut: amux's own keys, then macOS's.
    func chordConflict(_ c: DictChord) -> String? {
        let ours: [(chord: DictChord, what: String)] = [
            (DictChord(code: "Space", opt: true), "open Quick Ask"),
            (DictChord(code: "Space", ctrl: true, opt: true), "show amux"),
            (DictChord(code: "KeyR", ctrl: true, opt: true), "start a recording"),
            (DictChord(code: "KeyV", cmd: true, ctrl: true), "paste the last dictation"),
        ]
        var system: [DictSystemKey] = []
        if let all = UserDefaults(suiteName: "com.apple.symbolichotkeys")?.dictionary(forKey: "AppleSymbolicHotKeys") {
            for (k, v) in all {
                guard let id = Int(k), let d = v as? [String: Any] else { continue }
                let on = (d["enabled"] as? NSNumber)?.boolValue ?? false
                let params = ((d["value"] as? [String: Any])?["parameters"] as? [Int]) ?? []
                system.append(DictSystemKey(id: id, enabled: on, keyCode: params.count > 2 ? params[1] : -1, mods: params.count > 2 ? params[2] : 0))
            }
        }
        return dictChordConflict(c, system: system, ours: ours)
    }

    private static var chordRef: EventHotKeyRef?
    private static var chordHandler: EventHandlerRef?

    /// Registers the shortcut in Prefs (none: unregisters). The reason when it cannot.
    /// A quiet test copy checks it and registers nothing.
    @discardableResult
    func applyChord() -> String? {
        if let r = Self.chordRef { UnregisterEventHotKey(r); Self.chordRef = nil }
        guard let c = DictChord(Self.prefs.toggleChord) else { return nil }
        if desktopTestMode { return nil }
        if Self.chordHandler == nil {
            var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
            // Its own signature ('amxd'), so amux-desktop.swift's handler is never asked about it.
            InstallEventHandler(GetApplicationEventTarget(), { _, event, _ in
                var hk = EventHotKeyID()
                GetEventParameter(event, EventParamName(kEventParamDirectObject), EventParamType(typeEventHotKeyID), nil,
                                  MemoryLayout<EventHotKeyID>.size, nil, &hk)
                guard hk.signature == OSType(0x616D7864) else { return OSStatus(eventNotHandledErr) }
                DispatchQueue.main.async { GlobalDictation.shared.toggleKey() }
                return noErr
            }, 1, &spec, nil, &Self.chordHandler)
        }
        var ref: EventHotKeyRef?
        let st = RegisterEventHotKey(UInt32(c.keyCode), UInt32(c.carbonMods), EventHotKeyID(signature: OSType(0x616D7864), id: 1),
                                     GetApplicationEventTarget(), 0, &ref)
        guard st == noErr else {
            dlog("verdict=global_dictation_toggle_key_refused chord=\(c.text) why=taken status=\(st)")
            return st == OSStatus(eventHotKeyExistsErr) ? "Another app already uses \(c.symbols)" : "macOS refused \(c.symbols) (\(st))"
        }
        Self.chordRef = ref
        dlog("verdict=global_dictation_toggle_key chord=\(c.text) registered=1")
        return nil
    }

    /// The shortcut: starts a take, or ends the one running.
    func toggleKey() {
        dlog("verdict=global_dictation_toggle_key pressed=1 running=\(running ? 1 : 0)")
        clicked()
    }

    /// A flagsChanged from another app: the hold key going down or up, or any
    /// other modifier (which makes a held key a chord, not dictation).
    func holdKeyEvent(keyCode: UInt16, flags: UInt, at: TimeInterval = ProcessInfo.processInfo.systemUptime) {
        if let d = Self.prefs.hold.isDown(keyCode: keyCode, flags: flags) { globeChanged(down: d, at: at) }
        // ⌃ with the hold key asks for command mode; it does not make the press a chord.
        else if keyCode == 59 || keyCode == 62 { if running, commandSelection == nil, flags & NSEvent.ModifierFlags.control.rawValue != 0 { commandSelection = selectedText() } }
        else if down { used = true; cancelPrelisten() }
    }

    private static var front = (down: false, used: false, held: false)
    private static var frontWork: DispatchWorkItem?
    /// Right ⌥ or Right ⌘ held in amux: the page dictates, sent as 🌐 is.
    /// `keyCode` nil is a key press, which makes the hold a chord.
    fileprivate func amuxFrontKey(keyCode: UInt16?, flags: UInt) {
        let k = Self.prefs.hold
        // Letting go of a hold that runs a take still has to arrive.
        guard k != .fn, !running || Self.front.held || keyCode != nil else { return }
        guard let code = keyCode, let d = k.isDown(keyCode: code, flags: flags) else {
            if Self.front.down { Self.front.used = true }
            return
        }
        // A take left running hands-free ends on the key, as in any other app.
        if running, !Self.front.held { if d { finish() }; return }
        let app = NSApp.delegate as? AppDelegate
        if d {
            Self.front = (true, false, false)
            Self.frontWork?.cancel()
            let w = DispatchWorkItem {
                guard Self.front.down, !Self.front.used else { return }
                Self.front.held = true
                app?.sendGlobe("Globe Hold")
            }
            Self.frontWork = w
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.25, execute: w)
        } else {
            Self.frontWork?.cancel()
            let wasHeld = Self.front.held
            Self.front = (false, false, false)
            if wasHeld { app?.sendGlobe("Globe Release") }
        }
    }
}

// ── Dictating in amux itself ──
// One bar everywhere (owner, 2026-12-24: "there's still a mixup ... when I do
// the dictation button it opens this"): with amux in front, the bar used to hand
// a click, 🌐 and hotkeys to the page, which opened a second recorder of its
// own. Now the page only says which box is meant and which worker it is, and
// the bar runs the take. Messages from the page (amuxDictBar):
// {op: "start", hold: Bool, session, context, hints: [String], input}. To the
// page: window._dictBarAim() before a clicked take, window._dictBarInsert(text)
// after one. A page too old for them gets ⌘V, as any app does.
// Logs: verdict=global_dictation_page_{typed,aimed}.
extension GlobalDictation {
    fileprivate static var testAmuxFront = false
    func inFront() -> NSRunningApplication? {
        // A test copy is never in front; it says whether to act as if it were.
        if desktopTestMode { return Self.testAmuxFront ? .current : NSWorkspace.shared.frontmostApplication }
        return NSWorkspace.shared.frontmostApplication
    }
    func isAmux(_ a: NSRunningApplication?) -> Bool { a?.processIdentifier == ProcessInfo.processInfo.processIdentifier }

    private var app: AppDelegate? { NSApp.delegate as? AppDelegate }
    private func page() -> DashboardWindowController? {
        app?.focusedPage() ?? (desktopTestMode ? app?.controllers.first(where: { app?.isShown($0) == true }) : nil)
    }

    /// The page to type into, or nil when the caret is in something of the app
    /// that is not that page (the find bar, another site in a pane): ⌘V goes there.
    func pageToType() -> DashboardWindowController? {
        guard let c = page() else { return nil }
        if desktopTestMode { return c }
        guard let r = c.webView.window?.firstResponder as? NSView else { return c }
        if r.isDescendant(of: c.webView) { return c }
        var v: NSView? = r
        while let x = v { if x is WKWebView || x is NSText { return nil }; v = x.superview }
        return c
    }

    func pageMessage(_ d: [String: Any], from c: DashboardWindowController) {
        if let h = d["hints"] as? [String] { hints = h }
        if let i = d["input"] as? String { input = i }
        guard d["op"] as? String == "start" else { return }
        if running { finish(); return }
        let hold = d["hold"] as? Bool == true
        // 🌐 was let go before the page asked: that was a tap.
        if hold, !amuxHeld { dlog("verdict=global_dictation_hold_already_over"); return }
        pageInfo = d
        pressedAt = Date()
        target = .current
        held = hold
        startMic()
        begin(how: hold ? "amux_hold" : "amux_page")
        if !running { held = false }
    }

    /// Asks the page for the box, the worker and the text around the caret.
    fileprivate func aimPage() {
        pageInfo = [:]
        guard let c = page() else { return }
        c.webView.evaluateJavaScript("typeof window._dictBarAim === 'function' ? window._dictBarAim() : null") { [weak self] r, _ in
            if let d = r as? [String: Any] { self?.pageInfo = d }
            dlog("verdict=global_dictation_page_aimed view=\(c.viewHash) told=\(r is [String: Any] ? 1 : 0)")
        }
    }

    /// 🌐 while amux is in front. True when a take of the bar's used the key, so
    /// the page is not sent it.
    func amuxKey(_ combo: String) -> Bool {
        let now = ProcessInfo.processInfo.systemUptime
        switch combo {
        case "Globe Hold": amuxHeld = true; return running
        case "Globe Release":
            amuxHeld = false
            guard running, held else { return false }
            held = false
            finish()
            return true
        case "Globe" where running: finish(); return true
        case "Globe Globe":
            // The tail of a tap that just started or just ended a take.
            if running { if now - startedUp > 0.6 { finish() }; return true }
            return now - endedUp < 0.6
        default: return false
        }
    }

    fileprivate func typeInPage(_ text: String, _ c: DashboardWindowController, done: @escaping () -> Void) {
        lastText = text
        let arg = (try? JSONSerialization.data(withJSONObject: [text])).flatMap { String(data: $0, encoding: .utf8) } ?? "[\"\"]"
        c.webView.evaluateJavaScript("typeof window._dictBarInsert === 'function' ? window._dictBarInsert(\(arg)[0]) : 'paste'") { [weak self] r, e in
            guard let self = self else { return }
            let how = e == nil ? (r as? String ?? "paste") : "paste"
            dlog("verdict=global_dictation_page_typed how=\(how) view=\(c.viewHash)")
            switch how {
            case "typed": done()
            case "none":
                self.bar?.say("No text box is selected \u{00B7} click to copy", seconds: 8) {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(text, forType: .string)
                }
            default: _ = self.paste(text) { took in if took { done() } }
            }
        }
    }

    // ── A microphone that sends nothing ──

    /// Passed over for 30 minutes, or until another one is chosen.
    fileprivate func micSilent(_ name: String) -> Bool {
        guard let s = silentMic else { return false }
        return s.name == name && Date().timeIntervalSince(s.at) < 1800
    }

    /// The chosen microphone sending digital silence is swapped for the Mac's
    /// default mid-take, once, as the page does (app.js _dictSilentCheck).
    fileprivate func watchForSilentMic(_ serial: Int) {
        levelsSeen = 0; peak = 0
        let name = input
        guard !name.isEmpty, !micSilent(name), !desktopTestMode else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.6) { [weak self] in
            guard let self = self, self.running, self.takeSerial == serial, self.levelsSeen >= 6, self.peak < 0.005 else { return }
            self.silentMic = (name, Date())
            dlog("verdict=global_dictation_mic_silent_switched levels=\(self.levelsSeen)")
            self.stopMic()
            self.startMic()
            self.bar?.say("\(name) sends no sound. Using the Mac's microphone, keep talking", seconds: 4)
        }
    }
}

// ── What a take changes on this Mac, and putting it back ──
// Muting other sound (a setting, off by default), holding off the Globe key's
// own action while 🌐 dictates, and switching on an Electron app's text for
// Accessibility. Each prior value is written to <config>-dictation-restore-
// <bundle id>.json before the change, so a crash or kill mid-take is put right
// at the next launch. Logs: verdict=dictation_output_mute / dictation_globe_action /
// dictation_electron_text, each with op= and result=.
extension GlobalDictation {
    static let restoreStore = DictRestoreStore(url: configURL.deletingLastPathComponent().appendingPathComponent(
        configURL.deletingPathExtension().lastPathComponent + "-dictation-restore-\(Bundle.main.bundleIdentifier ?? "amux").json"))

    static var outputMute: DictOutputMute? {
        let env = ProcessInfo.processInfo.environment
        if desktopTestMode {
            // A test copy never touches this Mac's sound: a file stands in for it.
            guard let f = env["AMUX_DESKTOP_TEST_AUDIO_OUT"], !f.isEmpty else { return nil }
            return DictOutputMute(out: FileOutput(path: f), store: restoreStore)
        }
        return DictOutputMute(out: CoreAudioOutput(), store: restoreStore)
    }

    static var globeAction: DictGlobeAction? {
        if desktopTestMode {
            guard let f = ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_FN_USAGE"], !f.isEmpty else { return nil }
            return DictGlobeAction(get: { (try? String(contentsOfFile: f, encoding: .utf8)).flatMap { Int32($0.trimmingCharacters(in: .whitespacesAndNewlines)) } },
                                   update: { try? String($0).write(toFile: f, atomically: true, encoding: .utf8) }, store: restoreStore)
        }
        guard let t = tis else { return nil }
        return DictGlobeAction(get: { t.get() }, update: { t.update($0) }, store: restoreStore)
    }

    /// HIToolbox's private Globe key calls, the ones Athena's helper uses.
    private static let tis: (get: @convention(c) () -> Int32, update: @convention(c) (Int32) -> Void)? = {
        let any = UnsafeMutableRawPointer(bitPattern: -2)   // RTLD_DEFAULT
        guard let g = dlsym(any, "TISGetFnUsageType"), let u = dlsym(any, "TISUpdateFnUsageType") else {
            dlog("verdict=dictation_globe_action op=load result=missing")
            return nil
        }
        return (unsafeBitCast(g, to: (@convention(c) () -> Int32).self), unsafeBitCast(u, to: (@convention(c) (Int32) -> Void).self))
    }()

    static let electronText = DictElectronText(
        get: { pid, attr in
            var v: CFTypeRef?
            guard AXUIElementCopyAttributeValue(AXUIElementCreateApplication(pid), attr as CFString, &v) == .success else { return nil }
            return (v as? Bool) ?? (v as? NSNumber)?.boolValue
        },
        set: { pid, attr, on in
            AXUIElementSetAttributeValue(AXUIElementCreateApplication(pid), attr as CFString, (on ? kCFBooleanTrue : kCFBooleanFalse) as CFTypeRef).rawValue
        },
        store: restoreStore)

    private static func alive(_ pid: Int32, _ bundle: String) -> Bool {
        NSRunningApplication(processIdentifier: pid)?.bundleIdentifier == bundle
    }

    /// At launch: whatever a take that never ended left changed.
    fileprivate func adoptLeftovers() {
        let r = Self.restoreStore.value
        guard !r.isEmpty else { return }
        if r.mute != nil, let m = Self.outputMute { dlog("verdict=dictation_output_mute op=adopt \(m.release())") }
        if r.fnUsage != nil, let g = Self.globeAction { dlog("verdict=dictation_globe_action op=adopt \(g.release())") }
        if !r.electron.isEmpty {
            let n = desktopTestMode ? 0 : Self.electronText.restore(alive: Self.alive)
            dlog("verdict=dictation_electron_text op=adopt restored=\(n) of=\(r.electron.count)")
        }
        // Anything a test copy could not put back (no stand-in) is dropped, never left for the owner's app.
        Self.restoreStore.value = DictRestore()
    }

    /// As a take starts.
    fileprivate func takeHolds(how: String) {
        if Self.prefs.muteOutput, let m = Self.outputMute { dlog("verdict=dictation_output_mute op=hold \(m.hold())") }
        if Self.prefs.hold == .fn, let g = Self.globeAction { dlog("verdict=dictation_globe_action op=hold how=\(how) \(g.hold())") }
        exposeTarget()
    }

    /// As listening stops. The Globe key's action comes back a moment after
    /// 🌐 is let go, so that release is not the one that opens it.
    fileprivate func releaseHolds(why: String, globeDelay: Double) {
        if Self.restoreStore.value.mute != nil, let m = Self.outputMute { dlog("verdict=dictation_output_mute op=release why=\(why) \(m.release())") }
        guard !standingGlobe, Self.restoreStore.value.fnUsage != nil, let g = Self.globeAction else { return }
        if globeDelay <= 0 { dlog("verdict=dictation_globe_action op=release why=\(why) \(g.release())"); return }
        let serial = takeSerial
        DispatchQueue.main.asyncAfter(deadline: .now() + globeDelay) { [weak self] in
            guard let self = self, self.takeSerial == serial else { return }   // a new take holds it on
            dlog("verdict=dictation_globe_action op=release why=\(why) \(g.release())")
        }
    }

    /// The take's app, when it is built on Electron, shows its text to Accessibility.
    private func exposeTarget() {
        guard let app = target, app.processIdentifier != ProcessInfo.processInfo.processIdentifier else { return }
        let pid = app.processIdentifier, bundle = app.bundleIdentifier ?? "-"
        // Another app exposed by an earlier take is put back first.
        if !desktopTestMode { _ = Self.electronText.restore(keep: pid, alive: Self.alive) }
        guard dictIsElectron(app.bundleURL) else { return }
        // A test copy never touches the owner's apps.
        let r = desktopTestMode ? "result=test_copy" : Self.electronText.expose(pid: pid, bundle: bundle)
        dlog("verdict=dictation_electron_text op=expose app=\(bundle) \(r)")
    }

    /// The take's reads are over: put the app back as it was.
    func electronDone(why: String) {
        guard !desktopTestMode, !Self.restoreStore.value.electron.isEmpty, !running else { return }
        let n = Self.electronText.restore(alive: Self.alive)
        dlog("verdict=dictation_electron_text op=restore why=\(why) restored=\(n)")
    }
}

/// The system's default output through CoreAudio.
struct CoreAudioOutput: DictOutput {
    private func addr(_ sel: AudioObjectPropertySelector, _ scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress(mSelector: sel, mScope: scope, mElement: kAudioObjectPropertyElementMain)
    }
    private func device(_ uid: String) -> AudioObjectID? {
        for id in allDevices() where uidOf(id) == uid { return id }
        return nil
    }
    private func allDevices() -> [AudioObjectID] {
        var a = addr(kAudioHardwarePropertyDevices), n: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &n) == noErr else { return [] }
        var ids = [AudioObjectID](repeating: 0, count: Int(n) / MemoryLayout<AudioObjectID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &n, &ids) == noErr else { return [] }
        return ids
    }
    private func uidOf(_ id: AudioObjectID) -> String? {
        var a = addr(kAudioDevicePropertyDeviceUID), s: Unmanaged<CFString>?, n = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        guard AudioObjectGetPropertyData(id, &a, 0, nil, &n, &s) == noErr, let v = s?.takeRetainedValue() else { return nil }
        return v as String
    }
    var defaultUID: String? {
        var a = addr(kAudioHardwarePropertyDefaultOutputDevice), id = AudioObjectID(0), n = UInt32(MemoryLayout<AudioObjectID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &n, &id) == noErr, id != 0 else { return nil }
        return uidOf(id)
    }
    private func settable(_ id: AudioObjectID, _ a: inout AudioObjectPropertyAddress) -> Bool {
        var ok: DarwinBoolean = false
        return AudioObjectHasProperty(id, &a) && AudioObjectIsPropertySettable(id, &a, &ok) == noErr && ok.boolValue
    }
    func muted(_ uid: String) -> Bool? {
        guard let id = device(uid) else { return nil }
        var a = addr(kAudioDevicePropertyMute, kAudioDevicePropertyScopeOutput), v: UInt32 = 0, n = UInt32(MemoryLayout<UInt32>.size)
        guard settable(id, &a), AudioObjectGetPropertyData(id, &a, 0, nil, &n, &v) == noErr else { return nil }
        return v != 0
    }
    func setMuted(_ uid: String, _ on: Bool) -> Bool {
        guard let id = device(uid) else { return false }
        var a = addr(kAudioDevicePropertyMute, kAudioDevicePropertyScopeOutput), v: UInt32 = on ? 1 : 0
        return AudioObjectSetPropertyData(id, &a, 0, nil, UInt32(MemoryLayout<UInt32>.size), &v) == noErr
    }
    func volume(_ uid: String) -> Float? {
        guard let id = device(uid) else { return nil }
        var a = addr(kAudioHardwareServiceDeviceProperty_VirtualMainVolume, kAudioDevicePropertyScopeOutput), v: Float32 = 0, n = UInt32(MemoryLayout<Float32>.size)
        guard settable(id, &a), AudioObjectGetPropertyData(id, &a, 0, nil, &n, &v) == noErr else { return nil }
        return v
    }
    func setVolume(_ uid: String, _ v: Float) -> Bool {
        guard let id = device(uid) else { return false }
        var a = addr(kAudioHardwareServiceDeviceProperty_VirtualMainVolume, kAudioDevicePropertyScopeOutput), x = Float32(v)
        return AudioObjectSetPropertyData(id, &a, 0, nil, UInt32(MemoryLayout<Float32>.size), &x) == noErr
    }
}

/// A test copy's output: {"uid", "muted" (absent: no mute), "volume"} in a file.
struct FileOutput: DictOutput {
    let path: String
    private var d: [String: Any] { (try? Data(contentsOf: URL(fileURLWithPath: path))).flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:] }
    private func write(_ k: String, _ v: Any) -> Bool {
        var x = d; x[k] = v
        return (try? JSONSerialization.data(withJSONObject: x).write(to: URL(fileURLWithPath: path), options: .atomic)) != nil
    }
    var defaultUID: String? { d["uid"] as? String }
    func muted(_ uid: String) -> Bool? { uid == defaultUID ? d["muted"] as? Bool : nil }
    func setMuted(_ uid: String, _ on: Bool) -> Bool { write("muted", on) }
    func volume(_ uid: String) -> Float? { uid == defaultUID ? (d["volume"] as? NSNumber)?.floatValue : nil }
    func setVolume(_ uid: String, _ v: Float) -> Bool { write("volume", v) }
}

// ── Cleanup before the paste, with where the words go (Athena research items
// 1, 2 and 5, the Mac half; the server half is api/dictation_clean.rs) ──
// At release the bar reads the target app's context through Accessibility,
// only the kinds Dictation settings allow (context_kinds), and sends the words
// with it to POST /api/dictation/clean, which applies the dictionary, the
// formatting switches, the meta-task model and snippets within a budget. What
// comes back is pasted; a slow, failed or unreachable server pastes the words
// with the dictionary, as before. With the final pass on (always, or auto on a
// take of 20 s or more) the take is saved first and the server's second
// hearing is pasted when it comes in time. Captured text is never logged:
// lengths and a hash. Logs: verdict=dictation_context_captured,
// global_dictation_cleaned, global_dictation_done (cleaned=), dictation_server_settings.
extension GlobalDictation {
    private static var serverURL: URL {
        configURL.deletingLastPathComponent().appendingPathComponent(configURL.deletingPathExtension().lastPathComponent + "-dictation-server.json")
    }
    /// The last Dictation settings read from the server.
    static var server: DictServerSettings = (try? Data(contentsOf: serverURL)).flatMap { try? JSONDecoder().decode(DictServerSettings.self, from: $0) } ?? DictServerSettings() {
        didSet {
            try? JSONEncoder().encode(server).write(to: serverURL, options: .atomic)
            if #available(macOS 26.0, *) { DictationTake.language = server.language }
        }
    }

    /// Reads Dictation settings: at start and after each take, beside the dictionary.
    func refreshServerSettings() {
        if #available(macOS 26.0, *) { DictationTake.language = Self.server.language }
        (NSApp.delegate as? AppDelegate)?.api("/api/dictation/settings") { [weak self] obj in
            guard let o = obj as? [String: Any], let s = o["settings"] as? [String: Any], let now = DictServerSettings(server: s) else { return }
            guard now != Self.server else { return }
            let languageChanged = now.language != Self.server.language
            Self.server = now
            dlog("verdict=dictation_server_settings language=\(now.language.isEmpty ? "-" : now.language) final_pass=\(now.finalPass) context=\(now.kinds.filter { $0.value }.keys.sorted().joined(separator: ","))")
            // The ready recognizer was made for the old language.
            if languageChanged, let self = self, !self.running { self.warm = nil; self.prepare() }
        }
    }

    /// The take's target, as /api/dictation/clean reads it: only the kinds allowed.
    func captureContext() -> [String: String] {
        let t0 = Date(), k = Self.server
        var c: [String: String] = [:]
        if desktopTestMode {
            // A test copy never reads the owner's apps: a file stands in for the one in front.
            guard let f = ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_CONTEXT"],
                  let d = (try? Data(contentsOf: URL(fileURLWithPath: f))).flatMap({ try? JSONSerialization.jsonObject(with: $0) as? [String: String] }) else { return [:] }
            c = d
        } else if isAmux(target) {
            c = pageInfo["context"] as? [String: String] ?? [:]   // the page said, as the take began
        } else if let app = target {
            c = readContext(app, k)
        }
        let kindOf = ["app": "app", "bundle_id": "app", "window_title": "window_title", "document": "document", "url": "url",
                      "before": "surrounding", "after": "surrounding", "selection": "selection"]
        c = c.filter { k.allows(kindOf[$0.key] ?? "-") && !$0.value.isEmpty }
        let all = c.keys.sorted().map { c[$0]! }.joined(separator: "\u{1f}")
        dlog("verdict=dictation_context_captured kinds=\(c.keys.sorted().joined(separator: ",").ifEmpty("-")) bytes=\(all.utf8.count) hash=\(dictHash(all)) ms=\(Int(Date().timeIntervalSince(t0) * 1000)) electron=\(Self.restoreStore.value.electron.isEmpty ? 0 : 1)")
        return c
    }

    /// Accessibility reads of `app`, for the kinds allowed; nothing for a kind that is off.
    private func readContext(_ app: NSRunningApplication, _ k: DictServerSettings) -> [String: String] {
        var c: [String: String] = [:]
        if k.allows("app") { c["app"] = app.localizedName ?? ""; c["bundle_id"] = app.bundleIdentifier ?? "" }
        guard AXIsProcessTrusted() else { return c }
        let el = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(el, 0.2)
        func attr(_ e: AXUIElement, _ a: String) -> CFTypeRef? {
            var v: CFTypeRef?
            return AXUIElementCopyAttributeValue(e, a as CFString, &v) == .success ? v : nil
        }
        func asURL(_ v: CFTypeRef?) -> String? { (v as? URL)?.absoluteString ?? (v as? String) }
        if let w = attr(el, kAXFocusedWindowAttribute) {
            let win = w as! AXUIElement
            if k.allows("window_title"), let t = attr(win, kAXTitleAttribute) as? String { c["window_title"] = t }
            if let d = asURL(attr(win, kAXDocumentAttribute)) {
                if d.hasPrefix("file:"), k.allows("document") { c["document"] = URL(string: d)?.lastPathComponent ?? "" }
                else if d.hasPrefix("http"), k.allows("url") { c["url"] = d }
            }
        }
        guard let f = attr(el, kAXFocusedUIElementAttribute) else { return c }
        let field = f as! AXUIElement
        if (attr(field, kAXSubroleAttribute) as? String) == (kAXSecureTextFieldSubrole as String) { return c }
        if k.allows("url"), c["url"] == nil {
            // A browser's web area holds the page's address.
            var e: AXUIElement? = field
            for _ in 0..<12 {
                guard let cur = e else { break }
                if let u = asURL(attr(cur, "AXURL")), u.hasPrefix("http") { c["url"] = u; break }
                e = attr(cur, kAXParentAttribute).map { $0 as! AXUIElement }
            }
        }
        guard k.allows("surrounding") || k.allows("selection"), let value = attr(field, kAXValueAttribute) as? String else { return c }
        var range = CFRange(location: value.utf16.count, length: 0)
        if let r = attr(field, kAXSelectedTextRangeAttribute), CFGetTypeID(r) == AXValueGetTypeID() { AXValueGetValue(r as! AXValue, .cfRange, &range) }
        let s = dictSurrounding(value, location: range.location, length: range.length)
        if k.allows("surrounding") { c["before"] = s.before; c["after"] = s.after }
        if k.allows("selection") { c["selection"] = s.selection }
        return c
    }

    /// amux://test/dictbar?op=moved: a test copy's stand-in for switching apps mid-wait.
    fileprivate static var testMoved = false

    /// The cleanup budget: the server's model pass gets this long, the bar waits a little more.
    private static var cleanBudgetMs: Int { Int(ProcessInfo.processInfo.environment["AMUX_DICTATION_CLEAN_BUDGET_MS"] ?? "") ?? 800 }
    /// How long a take waits for the server's final pass before the device's words go in.
    private static var finalPassWaitS: Double { Double(ProcessInfo.processInfo.environment["AMUX_DICTATION_FINAL_PASS_WAIT_S"] ?? "") ?? 10 }

    /// After a take: cleaned (or heard again) by the server when it answers in
    /// time, else the words with the dictionary; then pasted and saved.
    fileprivate func deliver(_ r: DictationResult, fallback: String, context: [String: String], ms: Int, stopAt: Date) {
        var landed = false
        // This take's app: `target` is the next take's as soon as one starts.
        let into = target
        func land(_ text: String, how: String, extra: String) {
            guard !landed else { return }
            landed = true
            bar?.finishing(false)
            let pasted = insert(text, into: into)
            lastStopToTextMs = Int(Date().timeIntervalSince(stopAt) * 1000)
            let words = text.split(whereSeparator: { $0 == " " || $0 == "\n" }).count
            dlog("verdict=global_dictation_done words=\(words) ms=\(ms) finish_ms=\(r.finishMs) stop_to_text_ms=\(lastStopToTextMs) pasted=\(pasted ? 1 : 0) dict_words=\(dictionary.count) dict_changed=\(fallback == r.text ? 0 : 1) cleaned=\(how) moved=\(lastMoved ? 1 : 0) \(extra)app=\(into?.bundleIdentifier ?? "-")")
            refreshDictionary()
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { [weak self] in self?.writeTestState() }
        }
        let ctx: [String: Any] = context.isEmpty ? [:] : ["context": context]

        // The final pass: the server hears the take again; its words go in if they come in time.
        if Self.server.finalPassWanted(ms: r.ms), (r.audio?.count ?? 0) > 0 {
            let wait = Self.finalPassWaitS
            bar?.say("Hearing it again\u{2026}", seconds: wait)
            let t0 = Date()
            let late = DispatchWorkItem { [weak self] in
                guard self != nil else { return }
                land(fallback, how: "final_pass_late", extra: "wait_s=\(Int(wait)) ")
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + wait, execute: late)
            save(r, ms: ms, app: into, extra: ctx) { [weak self] stored in
                DispatchQueue.main.async {
                    guard self != nil, !landed else { return }
                    late.cancel()
                    self?.bar?.say("", seconds: 0)
                    land((stored?["text"] as? String) ?? fallback, how: stored?["text"] == nil ? "final_pass_failed" : "final_pass", extra: "server_ms=\(Int(Date().timeIntervalSince(t0) * 1000)) ")
                }
            }
            return
        }

        // Until the outbox has it, the take's audio waits where an interrupted
        // take's does, so a crash during cleanup loses nothing (recoverInterrupted).
        let held = DictationTakeFiles.newURL()
        do { try r.audio?.write(to: held, options: .atomic) }
        catch { dlog("verdict=dictation_take_not_held error=\(error.localizedDescription)") }
        let drop = { _ = try? FileManager.default.removeItem(at: held) }

        // Cleanup with the target's context, within a budget.
        bar?.finishing(true)
        let budget = Self.cleanBudgetMs, t0 = Date()
        var body: [String: Any] = ["text": r.text, "budget_ms": budget]
        if !context.isEmpty { body["context"] = context }
        let giveUp = DispatchWorkItem { [weak self] in
            guard let self = self, !landed else { return }
            land(fallback, how: "raw_late", extra: "budget_ms=\(budget) ")
            self.save(r, ms: ms, app: into); drop()
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + Double(budget + 400) / 1000, execute: giveUp)
        (NSApp.delegate as? AppDelegate)?.api("/api/dictation/clean", method: "POST", body: body, timeout: Double(budget + 400) / 1000) { [weak self] obj in
            guard let self = self, !landed else { return }
            giveUp.cancel()
            let o = obj as? [String: Any]
            guard let text = o?["text"] as? String, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                // An older server, no connection, or a refusal: the words as heard, with the dictionary.
                land(fallback, how: "raw", extra: "error=\((o?["error"] as? String ?? "no_answer").prefix(40).replacingOccurrences(of: " ", with: "_")) ")
                self.save(r, ms: ms, app: into); drop()
                return
            }
            let used = (o?["context_used"] as? [String])?.joined(separator: ",") ?? ""
            dlog("verdict=global_dictation_cleaned model=\((o?["model"] as? Bool) == true ? 1 : 0) outcome=\(o?["verdict"] as? String ?? "-") changed=\((o?["changed"] as? Bool) == true ? 1 : 0) context_used=\(used.ifEmpty("-")) ms=\(Int(Date().timeIntervalSince(t0) * 1000))")
            land(text, how: (o?["model"] as? Bool) == true ? "model" : "rules", extra: "")
            self.save(r, ms: ms, app: into, pasted: text, cleaned: true); drop()
        }
    }
}

// ── Command mode (Wispr Flow's): hold ⌃ with the dictation key over selected text ──
extension GlobalDictation {
    /// The focused field's selected text in the app the take is for, or nil
    /// (nothing selected, a password field, or no Accessibility permission).
    fileprivate func selectedText() -> String? {
        guard let app = target, app.processIdentifier != ProcessInfo.processInfo.processIdentifier, AXIsProcessTrusted() else { return nil }
        let el = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(el, 0.2)
        var f: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, kAXFocusedUIElementAttribute as CFString, &f) == .success, let fv = f else { return nil }
        let field = fv as! AXUIElement
        var sub: CFTypeRef?
        if AXUIElementCopyAttributeValue(field, kAXSubroleAttribute as CFString, &sub) == .success, (sub as? String) == (kAXSecureTextFieldSubrole as String) { return nil }
        var v: CFTypeRef?
        guard AXUIElementCopyAttributeValue(field, kAXSelectedTextAttribute as CFString, &v) == .success, let s = v as? String,
              !s.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return s
    }

    /// The take was an instruction for the selection: the server rewrites the
    /// selection and the answer is pasted over it, only into the app it was
    /// said to. Nothing is pasted when the server cannot do it, so the
    /// selection is never replaced by the instruction itself.
    fileprivate func command(_ instruction: String, selection: String, context: [String: String], stopAt: Date) {
        let into = target, t0 = Date()
        bar?.finishing(true)
        var body: [String: Any] = ["instruction": instruction, "selection": selection, "budget_ms": 8000]
        if !context.isEmpty { body["context"] = context }
        (NSApp.delegate as? AppDelegate)?.api("/api/dictation/command", method: "POST", body: body, timeout: 9) { [weak self] obj in
            guard let self = self else { return }
            self.bar?.finishing(false)
            let o = obj as? [String: Any]
            let ms = Int(Date().timeIntervalSince(t0) * 1000)
            guard let text = o?["text"] as? String, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                let why = (o?["verdict"] as? String) ?? (o?["error"] as? String) ?? "no_answer"
                dlog("verdict=dictation_command_failed why=\(why.prefix(60).replacingOccurrences(of: " ", with: "_")) ms=\(ms)")
                self.lastText = instruction
                self.bar?.say("Command did not run. Your text is unchanged", seconds: 5)
                return
            }
            let front = NSWorkspace.shared.frontmostApplication
            let moved = desktopTestMode ? Self.testMoved : (into != nil && front?.processIdentifier != into?.processIdentifier)
            self.lastText = text
            self.lastStopToTextMs = Int(Date().timeIntervalSince(stopAt) * 1000)
            if moved {
                dlog("verdict=dictation_command_done pasted=0 moved=1 ms=\(ms)")
                self.bar?.say("You moved to another app. \u{2303}\u{2318}V pastes it", seconds: 8)
                return
            }
            let pasted = self.paste(text)
            dlog("verdict=dictation_command_done pasted=\(pasted ? 1 : 0) moved=0 ms=\(ms) selection_chars=\(selection.count) answer_chars=\(text.count) route=\((o?["route"] as? String) ?? "-")")
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { [weak self] in self?.writeTestState() }
        }
    }
}

private extension String {
    func ifEmpty(_ s: String) -> String { isEmpty ? s : self }
}
