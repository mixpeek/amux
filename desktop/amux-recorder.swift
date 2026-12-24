// The Mac app's side of the native recorder (amux-recorder-core.swift):
// the page bridge, the menu bar dot, the hotkey, quit handling, test hooks.

import Cocoa
import CoreAudio
import UserNotifications

// MARK: - The app's side: the page bridge, the menu bar dot, the hotkey

var recorderStatusItem: NSStatusItem?
var meetingTimer: Timer?
var recorderPushTimer: Timer?
var recordHotKeyHandler: (() -> Void)?

extension AppDelegate {
    func setUpRecorder() {
        let r = NativeRecorder.shared
        r.recoverInterrupted()
        r.onChange = { [weak self] in self?.recorderChanged() }
        LiveTranscript.hints = { GlobalDictation.shared.expected }
        r.onLive = { [weak self] in self?.pushRecorderLive($0) }
        r.startShipping(host: self)
        recordHotKeyHandler = { [weak self] in self?.toggleRecording(nil) }
        meetingTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in self?.checkMeeting() }
        meetingTimer?.tolerance = 0.2
        setUpScreenRecorder()
    }

    // ── Calls ──
    // "ask" (the default): the meeting pill asks when a call starts. "auto":
    // recording starts by itself. "off": neither. Never records without a
    // press or the setting. A call is a calling app or a browser using the
    // microphone. The rules are in amux-meeting-core.swift, the pill and what
    // it does in amux-meeting-pill.swift.
    static let meetingApps: Set<String> = ["us.zoom.xos", "com.microsoft.teams", "com.microsoft.teams2", "com.apple.FaceTime",
        "com.tinyspeck.slackmacgap", "com.cisco.webexmeetingsapp", "com.cisco.webex.meetings", "com.google.Chrome",
        "com.apple.Safari", "company.thebrowser.Browser", "org.mozilla.firefox", "com.microsoft.edgemac", "com.brave.Browser", "com.hnc.Discord"]

    var meetingMode: String {
        get { meetingDefaults.string(forKey: "amuxRecorderMeeting") ?? "ask" }
        set { meetingDefaults.set(newValue, forKey: "amuxRecorderMeeting") }
    }
    var meetingSystemAudio: Bool {
        // On until it is turned off: a call has two sides.
        get { meetingDefaults.object(forKey: "amuxRecorderSystem") as? Bool ?? true }
        set { meetingDefaults.set(newValue, forKey: "amuxRecorderSystem") }
    }

    /// The apps capturing audio right now, other than this one, by bundle id
    /// (macOS 14.2 and later; nil before, and the device-level guess is used).
    /// A browser captures in a helper process (com.google.Chrome.helper,
    /// Safari's com.apple.WebKit.GPU), so the ids are matched by prefix.
    func appsCapturingAudio() -> [String]? {
        guard #available(macOS 14.2, *) else { return nil }
        var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyProcessObjectList,
                                              mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size) == noErr else { return nil }
        var procs = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &procs) == noErr else { return nil }
        let me = getpid()
        var out: [String] = []
        for p in procs {
            var running: UInt32 = 0
            var n = UInt32(MemoryLayout<UInt32>.size)
            var a = AudioObjectPropertyAddress(mSelector: kAudioProcessPropertyIsRunningInput,
                                               mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
            guard AudioObjectGetPropertyData(p, &a, 0, nil, &n, &running) == noErr, running != 0 else { continue }
            var pid: pid_t = 0
            n = UInt32(MemoryLayout<pid_t>.size)
            a.mSelector = kAudioProcessPropertyPID
            if AudioObjectGetPropertyData(p, &a, 0, nil, &n, &pid) == noErr, pid == me { continue }
            var bid: CFString = "" as CFString
            n = UInt32(MemoryLayout<CFString>.size)
            a.mSelector = kAudioProcessPropertyBundleID
            if AudioObjectGetPropertyData(p, &a, 0, nil, &n, &bid) == noErr { out.append(bid as String) }
        }
        return out
    }

    func micInUseElsewhere() -> Bool {
        var dev = AudioDeviceID(0)
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        var addr = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultInputDevice,
                                              mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &dev) == noErr, dev != 0 else { return false }
        var running: UInt32 = 0
        size = UInt32(MemoryLayout<UInt32>.size)
        addr.mSelector = kAudioDevicePropertyDeviceIsRunningSomewhere
        guard AudioObjectGetPropertyData(dev, &addr, 0, nil, &size, &running) == noErr else { return false }
        return running != 0
    }

    func postMeetingNotice(_ title: String, _ body: String) {
        let c = UNMutableNotificationContent()
        c.title = title
        c.body = body
        c.userInfo = ["recorder_meeting": 1]
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: "recorder-meeting", content: c, trigger: nil))
    }

    /// The notice stands in for the pill: a click records, or keeps recording.
    func meetingNotificationClicked() {
        NSLog("amux-desktop: verdict=recorder_meeting_record_clicked active=%d", NativeRecorder.shared.isActive ? 1 : 0)
        if !NativeRecorder.shared.isActive { startMeeting(video: false) } else if meetingWatch.countingFrom != nil { keepRecording() }
    }

    /// What a recording started outside the page hears: the hotkey, the menu
    /// bar and the meeting pill.
    var recorderSources: [String] {
        let s = meetingSystemAudio && NativeRecorder.systemAudioAvailable ? ["mic", "system"] : ["mic"]
        return desktopTestMode ? s.map { $0 == "mic" ? "tone" : "tone2" } : s
    }

    /// "Record screen" (MSG-164011): picture, microphone and the Mac's sound in
    /// one recording. A region is chosen first, so Esc records nothing at all.
    func startWithPicture(_ d: [String: Any], sources: [String]) {
        guard #available(macOS 13.0, *) else { NativeRecorder.shared.lastError = "recording the screen needs macOS 13"; recorderChanged(); return }
        var d = d
        let go: () -> Void = {
            let r = NativeRecorder.shared
            if let e = r.start(sources: sources) { r.lastError = e; NSLog("amux-desktop: verdict=recorder_start_refused error=%@", e) }
            else { screenLedRecording = r.status()["id"] as? String ?? ""; self.addPicture(d) }
            self.recorderChanged()
        }
        guard d["mode"] as? String == "region", d["rect"] == nil, !desktopTestMode else { go(); return }
        pickRegion { picked in
            guard let (display, rect) = picked else { NSLog("amux-screenrec: verdict=screen_region_cancelled"); self.recorderChanged(); return }
            d["display"] = NSNumber(value: display)
            d["rect"] = ["x": Double(rect.minX), "y": Double(rect.minY), "w": Double(rect.width), "h": Double(rect.height)]
            go()
        }
    }

    /// `window.webkit.messageHandlers.amuxRecorder.postMessage({op})` from the
    /// Record tab: start (with `sources`), stop, pause, resume, status.
    func recorderMessage(_ d: [String: Any], from c: DashboardWindowController) {
        let r = NativeRecorder.shared
        if (d["op"] as? String ?? "").hasPrefix("screen_") { screenRecMessage(d, from: c); return }
        switch d["op"] as? String ?? "" {
        case "start":
            var wanted = (d["sources"] as? [String]) ?? ["mic"]
            // Tests only: the page's own button, without a permission prompt.
            if desktopTestMode, ProcessInfo.processInfo.environment["AMUX_RECORDER_FAKE_MIC"] == "1" {
                let speech = ProcessInfo.processInfo.environment["AMUX_RECORDER_SPEECH"] != nil
                wanted = wanted.map { $0 == "mic" ? (speech ? "speech" : "tone") : $0 == "system" ? (speech ? "speech2" : "tone2") : $0 }
            }
            if let v = d["video"] as? [String: Any], !r.isActive { startWithPicture(v, sources: wanted) }
            else if let e = r.start(sources: wanted) { r.lastError = e; NSLog("amux-desktop: verdict=recorder_start_refused error=%@", e) }
        // The picture of the recording that is running: on, off, or elsewhere.
        case "video_add", "video_switch": addPicture(d)
        case "video_drop": if #available(macOS 13.0, *) { r.dropVideo() }
        case "stop": stopRecording(why: "page")
        case "pause": r.pause()
        case "resume": r.resume()
        case "settings":
            if let m = d["meeting"] as? String, ["off", "ask", "auto"].contains(m) { meetingMode = m }
            if let sys = d["system"] as? Bool { meetingSystemAudio = sys }
            if let on = d["pill"] as? Bool { meetingPillOn = on }
            if let on = d["auto_stop"] as? Bool { meetingAutoStop = on }
            if let on = d["film"] as? Bool { meetingFilms = on }
            if let app = d["unmute"] as? String { meetingMuted = meetingMuted.filter { $0 != app } }
            // The microphone to record from; "" is the system default.
            if let inp = d["input"] as? String { UserDefaults.standard.set(inp, forKey: "recorderInputDevice") }
        default: break
        }
        pushRecorderStatus(to: [c])
        recorderChanged()
    }

    @objc func toggleRecording(_ sender: Any?) {
        let r = NativeRecorder.shared
        if r.isActive { stopRecording(why: "hotkey_or_menu"); return } else if let e = r.start(sources: recorderSources) { r.lastError = e }
        recorderChanged()
    }
    @objc func pauseOrResumeRecording(_ sender: Any?) {
        let r = NativeRecorder.shared
        if r.state == "paused" { r.resume() } else { r.pause() }
    }
    @objc func openRecordTab(_ sender: Any?) {
        guard let s = serverURL else { return }
        openWindow(url: URL(string: normalized(s.absoluteString) + "/#view=record"), frame: nil)
    }

    func pushRecorderStatus(to cs: [DashboardWindowController]) {
        var st = NativeRecorder.shared.status()
        st["meeting"] = meetingMode
        st["pill"] = meetingPillOn
        st["auto_stop"] = meetingAutoStop
        st["film"] = meetingFilms
        st["muted"] = meetingMuted.map { ["id": $0, "name": AppDelegate.meetingName($0)] }
        if #available(macOS 13.0, *) { st["video_available"] = true }
        guard let data = try? JSONSerialization.data(withJSONObject: st),
              let json = String(data: data, encoding: .utf8) else { return }
        for c in cs where c.webView.url.map(isServerURL) ?? false {
            c.webView.evaluateJavaScript("window._nativeRecorderStatus && window._nativeRecorderStatus(\(json)); 0", completionHandler: nil)
        }
    }

    /// Words as they are heard, straight to every open page (no network in between).
    func pushRecorderLive(_ body: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: body), let json = String(data: data, encoding: .utf8) else { return }
        for c in controllers where c.window?.isVisible == true && (c.webView.url.map(isServerURL) ?? false) {
            c.webView.evaluateJavaScript("window._nativeRecorderLive && window._nativeRecorderLive(\(json)); 0", completionHandler: nil)
        }
    }

    func recorderChanged() {
        let r = NativeRecorder.shared
        if #available(macOS 13.0, *), CameraBubble.shared.live, !ScreenRecorder.shared.isActive,
           !r.isActive || r.picture == nil { CameraBubble.shared.close(why: "stopped") }
        pushRecorderStatus(to: controllers)
        syncMeetingPill()
        if r.isActive {
            if recorderStatusItem == nil {
                let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
                let menu = NSMenu()
                menu.addItem(NSMenuItem(title: "Pause", action: #selector(pauseOrResumeRecording(_:)), keyEquivalent: ""))
                menu.addItem(NSMenuItem(title: "Stop recording", action: #selector(toggleRecording(_:)), keyEquivalent: ""))
                menu.addItem(.separator())
                menu.addItem(NSMenuItem(title: "Open recordings", action: #selector(openRecordTab(_:)), keyEquivalent: ""))
                menu.items.forEach { $0.target = self }
                item.menu = menu
                recorderStatusItem = item
            }
            recorderPushTimer?.invalidate()
            recorderPushTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
                self?.updateRecorderItem()
                self?.pushRecorderStatus(to: self?.controllers.filter { $0.window?.isVisible == true } ?? [])
            }
            updateRecorderItem()
        } else {
            recorderPushTimer?.invalidate(); recorderPushTimer = nil
            if let item = recorderStatusItem { NSStatusBar.system.removeStatusItem(item); recorderStatusItem = nil }
        }
    }

    func updateRecorderItem() {
        let r = NativeRecorder.shared
        guard let item = recorderStatusItem else { return }
        let ms = (r.status()["elapsed_ms"] as? Int64) ?? 0
        let t = ms / 1000
        let clock = t >= 3600 ? String(format: "%d:%02d:%02d", t / 3600, (t / 60) % 60, t % 60) : String(format: "%d:%02d", t / 60, t % 60)
        let paused = r.state == "paused"
        let s = NSMutableAttributedString(string: paused ? "❙❙ " : "● ", attributes: [.foregroundColor: paused ? NSColor.secondaryLabelColor : NSColor.systemRed])
        s.append(NSAttributedString(string: clock, attributes: [.font: NSFont.monospacedDigitSystemFont(ofSize: 12, weight: .regular)]))
        item.button?.attributedTitle = s
        item.button?.toolTip = "amux is recording" + (r.lastError.map { " (" + $0 + ")" } ?? "")
        item.menu?.items.first?.title = paused ? "Resume" : "Pause"
    }

    /// Quitting while recording: ask, unless macOS is shutting the app down,
    /// in which case the recording is stopped and saved first.
    func recorderAllowsQuit(fromSignal: Bool) -> Bool {
        let r = NativeRecorder.shared
        guard r.isActive else { return true }
        if !fromSignal {
            let a = NSAlert()
            a.messageText = "A recording is in progress"
            a.informativeText = "Quitting stops it and saves what was recorded. Keep recording instead?"
            a.addButton(withTitle: "Keep recording")
            a.addButton(withTitle: "Stop and quit")
            if a.runModal() == .alertFirstButtonReturn {
                NSLog("amux-desktop: verdict=recorder_quit_cancelled")
                return false
            }
        }
        r.stop()
        NSLog("amux-desktop: verdict=recorder_stopped_for_quit signal=%d", fromSignal ? 1 : 0)
        return true
    }

    /// amux://test/recorder?op=start&sources=tone|stop|pause|resume|sleep&s=N|state
    /// writes the status to <state file>.recorder.json.
    func recorderTestHook(_ q: [URLQueryItem]) {
        let r = NativeRecorder.shared
        let v = { (k: String) in q.first { $0.name == k }?.value ?? "" }
        switch v("op") {
        case "start": if let e = r.start(sources: v("sources").split(separator: ",").map(String.init)) { r.lastError = e }
        case "stop": r.stop()
        case "pause": r.pause()
        case "resume": r.resume()
        case "sleep": r.simulateSleep(Double(v("s")) ?? 3)
        case "video_add": addPicture(["mode": v("mode")])
        case "video_drop": if #available(macOS 13.0, *) { r.dropVideo() }
        case "ship": r.ship()
        // Calls: which apps "are on the microphone", a pill button, the settings.
        case "mic_apps": testMicApps = Set(v("apps").split(separator: ",").compactMap { MeetingWatch.app(String($0), AppDelegate.meetingApps) })
        case "press": MeetingPill.shared.press(v("button"))
        case "meeting": meetingMode = v("mode"); meetingPillOn = v("pill") != "0"; meetingAutoStop = v("auto_stop") != "0"; meetingFilms = v("film") != "0"; meetingMuted = []; meetingSystemAudio = v("system") == "1"
        default: break
        }
        recorderChanged()
        if let path = ProcessInfo.processInfo.environment["AMUX_DESKTOP_TEST_STATE"] {
            var st = r.status()
            st["pill"] = MeetingPill.shared.shown
            st["muted"] = meetingMuted
            if let d = MeetingPill.shared.png() { try? d.write(to: URL(fileURLWithPath: path + ".pill.png")) }
            st["status_item"] = recorderStatusItem != nil
            st["spool"] = recorderSpoolRoot().path
            if let data = try? JSONSerialization.data(withJSONObject: st, options: [.sortedKeys]) {
                try? data.write(to: URL(fileURLWithPath: path + ".recorder.json"), options: .atomic)
            }
        }
    }
}

extension AppDelegate: RecorderHost {
    var recorderServer: URL? { serverURL }
    func recorderToken(_ go: @escaping (String?) -> Void) { withAPIToken(go) }
    func recorderSessionDelegate() -> URLSessionDelegate? { ServerTrustDelegate() }
}
