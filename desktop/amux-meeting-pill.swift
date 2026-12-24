// The meeting pill (MSG-160399): one small bar that stays above other apps
// while a call is on. It asks whether to record, shows that a recording runs
// and what it hears, asks which window to film, and counts down before it
// stops. When to do which is decided in amux-meeting-core.swift; the recorder
// does the work.
//
// It never takes the keyboard from the call, is left out of screen shares and
// recordings (sharingType none), and stays away while amux itself is in front,
// where the Record tab says the same. A quiet test copy draws it unseen.
//
// Verdicts: meeting_asked, meeting_answered, meeting_countdown,
// meeting_auto_stopped, meeting_kept, meeting_quiet, meeting_window_asked.

import Cocoa
import ScreenCaptureKit
import UserNotifications

/// Where the call settings live. A test copy has its own, so a test never
/// changes what the owner chose.
let meetingDefaults: UserDefaults = desktopTestMode ? UserDefaults(suiteName: "io.amux.desktop-test") ?? .standard : .standard

extension AppDelegate {
    static func pillSetting(_ k: String) -> Bool { meetingDefaults.object(forKey: k) as? Bool ?? true }
    var meetingPillOn: Bool {
        get { AppDelegate.pillSetting("amuxMeetingPill") }
        set { meetingDefaults.set(newValue, forKey: "amuxMeetingPill") }
    }
    var meetingAutoStop: Bool {
        get { AppDelegate.pillSetting("amuxMeetingAutoStop") }
        set { meetingDefaults.set(newValue, forKey: "amuxMeetingAutoStop") }
    }
    /// A call amux starts recording by itself is filmed too, as "With video" does.
    var meetingFilms: Bool {
        get { AppDelegate.pillSetting("amuxMeetingFilm") }
        set { meetingDefaults.set(newValue, forKey: "amuxMeetingFilm") }
    }
    var meetingMuted: [String] {
        get { meetingDefaults.stringArray(forKey: "amuxMeetingMuted") ?? [] }
        set { meetingDefaults.set(newValue, forKey: "amuxMeetingMuted") }
    }

    static func meetingName(_ bundle: String) -> String {
        if bundle == "com.apple.WebKit.GPU" { return "Safari" }
        if let u = NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundle) { return u.deletingPathExtension().lastPathComponent }
        return bundle.split(separator: ".").last.map(String.init) ?? bundle
    }
}

final class MeetingPill: NSObject {
    static let shared = MeetingPill()

    struct Choice { var title: String; var image: NSImage?; var go: () -> Void }
    enum Face {
        case none
        case ask(String)                    // the call, in words
        case recording
        case choose(String, [Choice])       // a question and its answers
        case ending(Int)                    // seconds left
        case quiet(Int)                     // minutes without a sound
        case note(String)
    }

    private(set) var face = Face.none
    private(set) var shown: [String: Any] = ["face": "none", "visible": false]
    private var actions: [String: () -> Void] = [:]
    private let clock = NSTextField(labelWithString: "")
    private let meters = PillMeters()
    private let detail = NSTextField(labelWithString: "")
    private var noteTimer: Timer?
    /// The recording that ran when the note went up; "" for none.
    private(set) var noteAbout = ""

    override init() {
        super.init()
        clock.font = .monospacedDigitSystemFont(ofSize: 12, weight: .semibold)
        detail.font = .systemFont(ofSize: 11)
        detail.textColor = .secondaryLabelColor
        detail.lineBreakMode = .byTruncatingTail
        detail.widthAnchor.constraint(lessThanOrEqualToConstant: 380).isActive = true
        meters.widthAnchor.constraint(equalToConstant: 44).isActive = true
        meters.heightAnchor.constraint(equalToConstant: 16).isActive = true
    }

    private lazy var panel: NSPanel = {
        let p = NSPanel(contentRect: NSRect(x: 0, y: 0, width: 320, height: 44), styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: true)
        p.level = .floating
        p.isOpaque = false
        p.backgroundColor = .clear
        p.hasShadow = true
        p.sharingType = .none
        p.hidesOnDeactivate = false
        p.isMovableByWindowBackground = true
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .ignoresCycle]
        if desktopTestQuiet { p.alphaValue = 0; p.ignoresMouseEvents = true }
        return p
    }()

    func show(_ f: Face) {
        noteTimer?.invalidate(); noteTimer = nil
        face = f
        if case .note = f {
            noteAbout = NativeRecorder.shared.status()["id"] as? String ?? ""
            noteTimer = Timer.scheduledTimer(withTimeInterval: 12, repeats: false) { [weak self] _ in self?.rest() }
        }
        build()
        place()
    }
    /// Back to what the recorder says: its strip while one runs, else nothing.
    func rest() { show(NativeRecorder.shared.isActive ? .recording : .none) }

    /// Press a button by name: the tests' way in, and the panel's own.
    @discardableResult
    func press(_ name: String) -> Bool {
        guard let a = actions[name] else { return false }
        a()
        return true
    }
    @objc private func pressed(_ b: NSButton) { press(b.identifier?.rawValue ?? "") }

    private func button(_ title: String, primary: Bool = false, _ go: @escaping () -> Void) -> NSButton {
        let b = NSButton(title: title, target: self, action: #selector(pressed(_:)))
        b.identifier = NSUserInterfaceItemIdentifier(title)
        b.bezelStyle = .rounded
        if primary { b.bezelColor = .controlAccentColor }
        actions[title] = go
        return b
    }
    private func label(_ s: String, bold: Bool = false) -> NSTextField {
        let l = NSTextField(labelWithString: s)
        l.font = .systemFont(ofSize: 12, weight: bold ? .semibold : .regular)
        l.lineBreakMode = .byTruncatingTail
        l.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        l.widthAnchor.constraint(lessThanOrEqualToConstant: 360).isActive = true
        return l
    }

    private func build() {
        noteDrag()  // before the size changes, which moves the corner too
        actions = [:]
        guard let app = NSApp.delegate as? AppDelegate else { return }
        var rows: [[NSView]] = []
        var name = "none", text = ""
        switch face {
        case .none: break
        case .ask(let call):
            name = "ask"; text = call
            rows = [[label(call, bold: true)],
                    [button("Record", primary: true) { app.answerMeeting("record") }, button("With video") { app.answerMeeting("video") },
                     button("Not now") { app.answerMeeting("dismiss") }, button("Never for this app") { app.answerMeeting("mute") }]]
        case .recording:
            name = "recording"
            let paused = NativeRecorder.shared.state == "paused"
            var row: [NSView] = [clock, meters]
            if #available(macOS 13.0, *) {
                row.append(NativeRecorder.shared.filming ? button("Stop video") { NativeRecorder.shared.dropVideo(); app.recorderChanged() }
                                                         : button("Add video") { app.askMeetingWindow() })
            }
            row.append(button(paused ? "Resume" : "Pause") { app.pauseOrResumeRecording(nil) })
            row.append(button("Stop") { app.stopRecording(why: "pill") })
            rows = [row, [detail]]
            refresh()
            text = detail.stringValue
        case .choose(let question, let choices):
            name = "choose"; text = question
            rows = [[label(question, bold: true)]]
            for c in choices {
                let b = button(c.title, c.go)
                b.image = c.image
                b.imagePosition = c.image == nil ? .noImage : .imageLeading
                b.lineBreakMode = .byTruncatingTail
                b.widthAnchor.constraint(lessThanOrEqualToConstant: 380).isActive = true
                rows.append([b])
            }
            rows.append([button("Only the sound") { NSLog("amux-desktop: verdict=meeting_window_asked answer=sound"); self.rest() }])
        case .ending(let s):
            name = "ending"; text = "The call ended. Stopping in \(s) s."
            rows = [[label(text, bold: true)], [button("Keep recording", primary: true) { app.keepRecording() }, button("Stop now") { app.stopRecording(why: "call_ended") }]]
        case .quiet(let m):
            name = "quiet"; text = "Nothing heard for \(m) minutes. Still recording."
            rows = [[label(text, bold: true)], [button("Keep recording", primary: true) { self.rest() }, button("Stop") { app.stopRecording(why: "quiet") }]]
        case .note(let s):
            name = "note"; text = s
            rows = [[label(s)], [button("OK") { self.rest() }]]
        }
        shown = ["face": name, "text": text, "buttons": actions.keys.sorted()]
        guard !rows.isEmpty else { return }
        let col = NSStackView(views: rows.map { r in
            let s = NSStackView(views: r); s.spacing = 8; return s
        })
        col.orientation = .vertical
        col.alignment = .leading
        col.spacing = 6
        col.edgeInsets = NSEdgeInsets(top: 10, left: 14, bottom: 10, right: 14)
        col.translatesAutoresizingMaskIntoConstraints = false
        let bg = NSVisualEffectView()
        bg.material = .hudWindow
        bg.state = .active
        bg.wantsLayer = true
        bg.layer?.cornerRadius = 14
        bg.layer?.masksToBounds = true
        bg.addSubview(col)
        NSLayoutConstraint.activate([
            col.leadingAnchor.constraint(equalTo: bg.leadingAnchor), col.trailingAnchor.constraint(equalTo: bg.trailingAnchor),
            col.topAnchor.constraint(equalTo: bg.topAnchor), col.bottomAnchor.constraint(equalTo: bg.bottomAnchor)])
        panel.contentView = bg
        panel.setContentSize(col.fittingSize)
    }

    private var spot: NSPoint?      // the top centre, where the person last left it
    /// A question shows even over amux; the recording strip does not.
    func place() {
        var want = true
        switch face {
        case .none: want = false
        case .recording: want = (NSApp.delegate as? AppDelegate)?.meetingPillOn == true && !(NSApp.isActive && !desktopTestQuiet)
        default: break
        }
        if want {
            if case .recording = face { noteDrag() }
            let v = NSScreen.main?.visibleFrame ?? .zero
            let at = spot ?? NSPoint(x: v.midX, y: v.maxY - 12)
            panel.setFrameOrigin(NSPoint(x: at.x - panel.frame.width / 2, y: at.y - panel.frame.height))
            lastOrigin = panel.frame.origin
            panel.orderFrontRegardless()
        } else { panel.orderOut(nil) }
        shown["visible"] = want
    }
    private var lastOrigin = NSPoint.zero
    private func noteDrag() {
        if panel.isVisible, lastOrigin != panel.frame.origin { spot = NSPoint(x: panel.frame.midX, y: panel.frame.maxY) }
        lastOrigin = panel.frame.origin
    }

    /// Once a second while a recording runs.
    func refresh() {
        guard case .recording = face else { return }
        let st = NativeRecorder.shared.status()
        let t = ((st["elapsed_ms"] as? Int64) ?? 0) / 1000
        let time = t >= 3600 ? String(format: "%d:%02d:%02d", t / 3600, (t / 60) % 60, t % 60) : String(format: "%d:%02d", t / 60, t % 60)
        let paused = st["state"] as? String == "paused"
        let s = NSMutableAttributedString(string: paused ? "❙❙ " : "● ", attributes: [.foregroundColor: paused ? NSColor.secondaryLabelColor : NSColor.systemRed])
        s.append(NSAttributedString(string: time))
        clock.attributedStringValue = s
        let tracks = st["tracks"] as? [String] ?? []
        let lv = st["levels"] as? [String: Double] ?? [:]
        meters.values = ["mic", "system"].filter { tracks.contains($0) }.map { lv[$0] ?? 0 }
        let v = st["video"] as? [String: Any] ?? [:]
        var words = tracks.contains("system") ? "You and the call" : "Only your side: the call's sound is off in Record settings"
        switch v["state"] as? String ?? "off" {
        case "starting": words += ", video starting"
        case "live": words += ", with " + (v["mode"] as? String == "window" ? "its window" : "the screen")
        case "hidden": words += ". The window is minimized, so its last picture stays"
        case "lost": words = v["error"] as? String ?? "The video stopped. The sound goes on."
        default: break
        }
        if paused { words = "Paused" }
        detail.stringValue = words
        detail.toolTip = words
        shown["text"] = words
        place()     // amux may have come to the front, or left it
    }

    /// The panel as a picture, for a test to look at.
    func png() -> Data? {
        guard let v = panel.contentView else { return nil }
        v.layoutSubtreeIfNeeded()
        guard let rep = v.bitmapImageRepForCachingDisplay(in: v.bounds) else { return nil }
        v.cacheDisplay(in: v.bounds, to: rep)
        return rep.representation(using: .png, properties: [:])
    }
}

/// One bar for each sound: yours, and the call's.
final class PillMeters: NSView {
    var values: [Double] = [] { didSet { needsDisplay = true } }
    override func draw(_ r: NSRect) {
        for (i, v) in values.enumerated() {
            let y = bounds.height - CGFloat(i + 1) * 7
            NSColor.tertiaryLabelColor.setFill()
            NSBezierPath(roundedRect: NSRect(x: 0, y: y, width: bounds.width, height: 4), xRadius: 2, yRadius: 2).fill()
            NSColor.systemGreen.setFill()
            NSBezierPath(roundedRect: NSRect(x: 0, y: y, width: max(4, bounds.width * CGFloat(min(1, v * 4))), height: 4), xRadius: 2, yRadius: 2).fill()
        }
    }
}

// MARK: - What the rules decide, done

var meetingWatch = MeetingWatch()
var meetingAskedApp = ""        // the app the last question was about
var testMicApps: Set<String>?   // a test's own list of apps on the microphone

extension AppDelegate {
    /// The calling apps on the microphone, or nil where macOS cannot name them.
    func meetingAppsOnMic() -> Set<String>? {
        // A test copy never listens to the owner's calls.
        if desktopTestMode { return testMicApps ?? [] }
        guard let apps = appsCapturingAudio() else { return nil }
        return Set(apps.compactMap { MeetingWatch.app($0, AppDelegate.meetingApps) })
    }

    /// Once a second. Without a recording and with asking off there is nothing to look at.
    func checkMeeting() {
        let r = NativeRecorder.shared
        meetingWatch.mode = meetingMode
        meetingWatch.autoStop = meetingAutoStop
        meetingWatch.muted = Set(meetingMuted)
        guard r.isActive || meetingMode != "off" else {
            if case .ask = MeetingPill.shared.face { MeetingPill.shared.show(.none) }
            return
        }
        var apps = meetingAppsOnMic()
        if apps == nil, !r.isActive {
            // Before macOS 14.2: the microphone is busy while a calling app
            // runs. Good enough to ask, never to stop.
            let running = NSWorkspace.shared.runningApplications.compactMap { $0.bundleIdentifier }
            apps = micInUseElsewhere() ? Set(running.filter { AppDelegate.meetingApps.contains($0) }.prefix(1)) : []
        }
        let st = r.isActive ? r.status() : [:]
        let level = (st["levels"] as? [String: Double])?.values.max() ?? 0
        for act in meetingWatch.tick(ProcessInfo.processInfo.systemUptime, onMic: apps, rec: r.isActive ? (st["id"] as? String ?? "?") : "",
                                     paused: r.state == "paused", level: level) { doMeeting(act) }
        if r.isActive { MeetingPill.shared.refresh() }
    }

    private func doMeeting(_ act: MeetingAct) {
        let pill = MeetingPill.shared
        switch act {
        case .ask(let app):
            meetingAskedApp = app
            // What the calendar says is on now, from the menu bar's own list.
            let now = Date().timeIntervalSince1970
            let e = menuBar?.nextEvent().flatMap { (($0["start_ts"] as? Int).map(Double.init) ?? .infinity) <= now + 600 ? $0 : nil }
            let title = (e?["title"] as? String).map { "\($0). Record it?" } ?? "A call started in \(AppDelegate.meetingName(app)). Record it?"
            NSLog("amux-desktop: verdict=meeting_asked app=%@ event=%d by=%@", app, e == nil ? 0 : 1, meetingPillOn ? "pill" : "notification")
            if meetingPillOn { pill.show(.ask(title)) } else { postMeetingNotice(title, "Click to record it with amux.") }
        case .withdraw:
            if case .ask = pill.face { pill.rest() }
            UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: ["recorder-meeting"])
        case .start(let app):
            NSLog("amux-desktop: verdict=recorder_meeting_detected mode=auto app=%@ film=%d", app, meetingFilms ? 1 : 0)
            meetingAskedApp = app       // whose window to film, before the recording has heard its call
            startMeeting(video: meetingFilms)
            if !meetingPillOn { postMeetingNotice("Recording this call", "amux started recording because a call began. Stop it from the menu bar.") }
        case .countdown(let s):
            if s == Int(MeetingRules.countdown) {
                NSLog("amux-desktop: verdict=meeting_countdown apps=%@", meetingWatch.call.sorted().joined(separator: ","))
                // Without the pill the question still has to reach the person.
                if !meetingPillOn { postMeetingNotice("The call ended", "Recording stops in \(s) seconds. Click to keep recording.") }
            }
            pill.show(.ending(s))
        case .keepGoing:
            NSLog("amux-desktop: verdict=meeting_kept why=call_is_back")
            pill.rest()
        case .stop(let app):
            NSLog("amux-desktop: verdict=meeting_auto_stopped app=%@", app)
            stopRecording(why: "call_ended")
            pill.show(.note("The call ended, so amux stopped recording and saved it."))
        case .quiet(let m):
            NSLog("amux-desktop: verdict=meeting_quiet minutes=%d", m)
            pill.show(.quiet(m))
        }
    }

    func answerMeeting(_ a: String) {
        NSLog("amux-desktop: verdict=meeting_answered answer=%@ app=%@", a, meetingAskedApp)
        switch a {
        case "record": startMeeting(video: false)
        case "video": startMeeting(video: true)
        case "mute":
            if let app = meetingWatch.mute() { meetingMuted = meetingMuted.filter { $0 != app } + [app] }
            MeetingPill.shared.show(.note("amux will not ask about \(AppDelegate.meetingName(meetingAskedApp)) again. Record settings has the list."))
        default:
            meetingWatch.dismiss(ProcessInfo.processInfo.systemUptime)
            MeetingPill.shared.show(.none)
        }
    }

    /// The sound starts at once; the question about the window comes after.
    func startMeeting(video: Bool) {
        let r = NativeRecorder.shared
        guard !r.isActive else { return }
        if let e = r.start(sources: recorderSources) {
            r.lastError = e
            NSLog("amux-desktop: verdict=recorder_start_refused error=%@", e)
            MeetingPill.shared.show(.note(e))
            recorderChanged()
            return
        }
        recorderChanged()
        if video { askMeetingWindow() }
    }

    func stopRecording(why: String) {
        NSLog("amux-desktop: verdict=recorder_stop_asked why=%@", why)
        NativeRecorder.shared.stop()
        MeetingPill.shared.show(.none)
        recorderChanged()
    }

    func keepRecording() {
        NSLog("amux-desktop: verdict=meeting_kept why=person")
        meetingWatch.undo()
        MeetingPill.shared.rest()
    }

    /// Film the call's window: at once when it is plain which one, else ask.
    func askMeetingWindow() {
        guard #available(macOS 13.0, *) else { return }
        let app = meetingWatch.call.sorted().first ?? (meetingAskedApp.isEmpty ? nil : meetingAskedApp)
        let film: ([String: Any]) -> Void = { [weak self] d in
            NSLog("amux-desktop: verdict=meeting_window_asked answer=%@", d["mode"] as? String ?? "?")
            self?.addPicture(d)
            MeetingPill.shared.rest()
        }
        let decide: ([MeetingWindow], [UInt32: NSImage]) -> Void = { all, shots in
            guard NativeRecorder.shared.isActive else { return }
            let (pick, offer) = meetingWindows(app, all)
            if let w = pick { film(["mode": "window", "window": NSNumber(value: w.id)]); return }
            MeetingPill.shared.show(.choose("Which window is the call?", offer.prefix(5).map { w in
                MeetingPill.Choice(title: w.app + (w.title.isEmpty ? "" : ": " + String(w.title.prefix(48))), image: shots[w.id]) { film(["mode": "window", "window": NSNumber(value: w.id)]) }
            } + [MeetingPill.Choice(title: "The whole screen, messages and all", image: nil) { film(["mode": "display"]) }]))
        }
        if desktopTestMode {
            // Made-up windows: a test copy never lists the owner's.
            decide([MeetingWindow(id: 1, bundle: "us.zoom.xos", app: "zoom.us", title: "Zoom Meeting", w: 1200, h: 800),
                    MeetingWindow(id: 2, bundle: "com.google.Chrome", app: "Google Chrome", title: "Quarterly plan", w: 1400, h: 900),
                    MeetingWindow(id: 3, bundle: "com.google.Chrome", app: "Google Chrome", title: "Inbox", w: 1000, h: 700)], [:])
            return
        }
        ScreenRecorder.sources { list in
            DispatchQueue.main.async {
                if let e = list["error"] as? String {
                    if list["permission"] as? Bool == false { CGRequestScreenCaptureAccess() }
                    MeetingPill.shared.show(.note("Recording the sound only. " + e))
                    return
                }
                let all = (list["windows"] as? [[String: Any]] ?? []).map {
                    MeetingWindow(id: $0["id"] as? UInt32 ?? 0, bundle: $0["bundle"] as? String ?? "", app: $0["app"] as? String ?? "", title: $0["title"] as? String ?? "",
                                  w: $0["width"] as? Int ?? 0, h: $0["height"] as? Int ?? 0)
                }
                let (pick, offer) = meetingWindows(app, all)
                guard pick == nil, #available(macOS 14.0, *) else { decide(all, [:]); return }
                Task { @MainActor in decide(all, await AppDelegate.thumbnails(offer.prefix(5).map { $0.id })) }
            }
        }
    }

    @available(macOS 14.0, *)
    static func thumbnails(_ ids: [UInt32]) async -> [UInt32: NSImage] {
        guard let c = try? await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true) else { return [:] }
        var out: [UInt32: NSImage] = [:]
        for w in c.windows where ids.contains(w.windowID) {
            let cfg = SCStreamConfiguration()
            (cfg.width, cfg.height) = screenPixels(w.frame.size, scale: 1, maxW: 160, maxH: 96)
            if let img = try? await SCScreenshotManager.captureImage(contentFilter: SCContentFilter(desktopIndependentWindow: w), configuration: cfg) {
                out[w.windowID] = NSImage(cgImage: img, size: NSSize(width: cfg.width / 2, height: cfg.height / 2))
            }
        }
        return out
    }

    /// The pill follows the recorder: shown when one starts, gone when it stops.
    func syncMeetingPill() {
        GlobalDictation.shared.bar?.recordingChanged()
        let pill = MeetingPill.shared, on = NativeRecorder.shared.isActive
        switch pill.face {
        case .none, .ask: if on { pill.show(.recording) }
        case .recording: if on { pill.show(.recording) } else { pill.show(.none) }
        case .choose, .ending, .quiet: if !on { pill.show(.none) }
        case .note:
            // "The call ended, saved" is about the last recording: a new one shows
            // that it is recording at once. A note about this one stays up.
            if on, (NativeRecorder.shared.status()["id"] as? String ?? "") != pill.noteAbout { pill.show(.recording) }
        }
    }
}
