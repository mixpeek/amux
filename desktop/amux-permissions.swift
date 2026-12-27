import Cocoa
import AVFoundation
import CoreBluetooth
import CoreLocation
import UserNotifications

// Settings > This Mac > Permissions: one on/off switch per macOS permission,
// all under this app's own entry in System Settings (owner, 2026-12-26: "they
// should all be a toggle on/off and leverage Amux as the app in Mac").
//
// - Off is real: `tccutil reset <service> <this app's bundle id>` removes the
//   grant, with no password. Never without the bundle id: that form resets the
//   permission for EVERY app on the Mac.
// - On is the owner's to confirm. macOS lets no app grant itself, so On shows
//   macOS's own prompt when it still will, else opens the page that lists the
//   app, and the switch follows within seconds of the click there.
// - Notifications and Location have no revoke, so those switches are amux's own
//   setting together with what macOS allows.
// - The first launch asks for all of them, one after another (`setUp`; owner,
//   2026-12-26: "make sure all permissions are requested on install"). Each is
//   asked for once, ever; one added in a later version is asked for then.
// - What macOS says is read in a fresh copy of this binary (`probe`): a running
//   process keeps some old answers (Screen Recording) until it is reopened.
//
// Verdicts: permission_turn_on, permission_turn_off, permission_revoked,
// permission_revoke_failed, permission_changed, permission_probe_failed,
// permission_setup_started, permission_setup_step, permission_setup_done.

struct MacPermission {
    let id: String, name: String, why: String
    /// tccutil's name for it, and its page under Privacy & Security. The service is empty
    /// for the two tccutil cannot reset: Notifications and Location.
    let service: String, pane: String
}

enum MacPermissions {
    static let list: [MacPermission] = [
        MacPermission(id: "accessibility", name: "Accessibility", why: "Computer use acts in apps; Share this Mac controls it from your other devices; dictation types into them; Quick Ask reads the text you selected.",
                      service: "Accessibility", pane: "Privacy_Accessibility"),
        MacPermission(id: "screen", name: "Screen Recording", why: "Computer use sees an app's window; Share this Mac shows the screen; screen recordings; Quick Ask attaches the window you were in.",
                      service: "ScreenCapture", pane: "Privacy_ScreenCapture"),
        MacPermission(id: "fulldisk", name: "Full Disk Access", why: "Files macOS protects: Desktop, Documents, Downloads, external drives, Mail and Messages. This is for the app; the amux server that runs workers has its own entry there, amux-server-rs.",
                      service: "SystemPolicyAllFiles", pane: "Privacy_AllFiles"),
        MacPermission(id: "microphone", name: "Microphone", why: "Dictation and recordings.",
                      service: "Microphone", pane: "Privacy_Microphone"),
        MacPermission(id: "camera", name: "Camera", why: "Your picture in recordings you start.",
                      service: "Camera", pane: "Privacy_Camera"),
        MacPermission(id: "location", name: "Location", why: "Where you are on the Map, and on the messages and recordings you attach it to.",
                      service: "", pane: "Privacy_LocationServices"),
        MacPermission(id: "bluetooth", name: "Bluetooth", why: "Live data from the devices you pick in the Bluetooth tab.",
                      service: "BluetoothAlways", pane: "Privacy_Bluetooth"),
        MacPermission(id: "automation", name: "Automation (iTerm)", why: "Opens a worker's terminal in iTerm.",
                      service: "AppleEvents", pane: "Privacy_Automation"),
        MacPermission(id: "notifications", name: "Notifications", why: "When a worker needs you.", service: "", pane: ""),
    ]
    static let iTerm = "com.googlecode.iterm2"
    static var iTermURL: URL? { NSWorkspace.shared.urlForApplication(withBundleIdentifier: iTerm) }
    static var appName: String { Bundle.main.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String ?? "Amux" }

    /// The last answers, by id: on / off / not set up / unknown. Main thread only.
    private static var states: [String: String] = [:]
    private static var refreshedAt = Date.distantPast
    private static var refreshing = false
    private static var again = false
    /// Turned on here and not granted yet: the row says where to finish.
    private static var pending: [String: Date] = [:]
    /// macOS refused the revoke: the row says to finish it in System Settings.
    private static var stuck: Set<String> = []
    /// Revoked, and not yet read back.
    private static var revoked: Set<String> = []
    private static var timer: Timer?
    private static var asker: CBCentralManager?

    /// A test copy's stand-ins, so a test never reads or changes the owner's
    /// grants: a JSON file of id to state, and a script in tccutil's place.
    private static var env: [String: String] { ProcessInfo.processInfo.environment }
    private static var fakeStates: String? { desktopTestMode ? env["AMUX_DESKTOP_TEST_PERMISSIONS"] : nil }
    private static var tccutil: String? { desktopTestMode ? env["AMUX_DESKTOP_TEST_TCCUTIL"] : "/usr/bin/tccutil" }

    /// One row per permission: id, name, for, state, and a note when there is something to do.
    static func all() -> [[String: String]] {
        if !refreshing, -refreshedAt.timeIntervalSinceNow > 5 { refresh() }
        let live = readHere()
        return list.compactMap { p in
            if p.id == "automation", iTermURL == nil, fakeStates == nil { return nil }
            var state = states[p.id] ?? live[p.id] ?? "unknown"
            var note = ""
            if p.id == "notifications", state == "on", !(AmuxDesktop.delegate.config.notifications ?? true) { state = "off" }
            if p.id == "location", state == "on", !(AmuxDesktop.delegate.config.location ?? true) { state = "off" }
            if state != "on", pending[p.id] != nil {
                note = p.id == "notifications" ? "Allow \(appName) in the System Settings page that opened."
                    : "Turn on \(appName) in the System Settings page that opened, or say yes to macOS's question."
            } else if state == "on", stuck.contains(p.id) {
                note = "macOS did not let amux take this back. Turn off \(appName) in the System Settings page that opened."
            } else if p.id == "screen", state == "on", live["screen"] == "off", fakeStates == nil {
                note = "Allowed. Quit and reopen amux to use it."
            } else if p.id == "automation", state == "unknown" {
                note = "macOS says only while iTerm is open."
            }
            return ["id": p.id, "name": p.name, "for": p.why, "state": state, "note": note]
        }
    }

    // ── Reading ──

    /// What this process is told. Asks for nothing.
    private static func readHere() -> [String: String] {
        func av(_ t: AVMediaType) -> String {
            switch AVCaptureDevice.authorizationStatus(for: t) {
            case .authorized: return "on"
            case .notDetermined: return "not set up"
            default: return "off"
            }
        }
        let bt: String
        switch CBManager.authorization {
        case .allowedAlways: bt = "on"
        case .notDetermined: bt = "not set up"
        default: bt = "off"
        }
        // Opening a file only Full Disk Access can read. A refusal also puts the
        // app in that System Settings list, so there is a switch there to turn on.
        let fd = open("/Library/Application Support/com.apple.TCC/TCC.db", O_RDONLY)
        if fd >= 0 { close(fd) }
        return ["accessibility": AXIsProcessTrusted() ? "on" : "off", "screen": CGPreflightScreenCaptureAccess() ? "on" : "off",
                "fulldisk": fd >= 0 ? "on" : "off", "microphone": av(.audio), "camera": av(.video), "bluetooth": bt]
    }

    static let probeKey = "AMUX_PERMISSION_PROBE"
    /// main() calls this first: a copy started as the probe prints and exits.
    static func answerProbe() {
        guard env[probeKey] == "1" else { return }
        if let d = try? JSONSerialization.data(withJSONObject: readHere()) { FileHandle.standardOutput.write(d) }
        exit(0)
    }

    /// macOS judges a child by the app that started it, so this answers for amux.
    private static func readFresh() -> [String: String]? {
        guard let bin = Bundle.main.executableURL else { return nil }
        let p = Process(), out = Pipe()
        p.executableURL = bin
        p.environment = env.merging([probeKey: "1"]) { $1 }
        p.standardOutput = out
        p.standardError = FileHandle.nullDevice
        do { try p.run() } catch {
            dlog("verdict=permission_probe_failed error=\(error.localizedDescription)")
            return nil
        }
        DispatchQueue.global().asyncAfter(deadline: .now() + 15) { if p.isRunning { p.terminate() } }
        let data = out.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        guard let d = (try? JSONSerialization.jsonObject(with: data)) as? [String: String] else {
            dlog("verdict=permission_probe_failed exit=\(p.terminationStatus)")
            return nil
        }
        return d
    }

    /// Whether this app may drive iTerm. `ask` shows macOS's question and waits for it.
    private static func automation(ask: Bool) -> String {
        guard var target = NSAppleEventDescriptor(bundleIdentifier: iTerm).aeDesc?.pointee else { return "unknown" }
        switch Int(AEDeterminePermissionToAutomateTarget(&target, typeWildCard, typeWildCard, ask)) {
        case 0: return "on"
        case Int(errAEEventNotPermitted): return "off"
        case -1744: return "not set up"   // errAEEventWouldRequireUserConsent
        default: return "unknown"         // iTerm is not running
        }
    }

    private static func notificationState(_ done: @escaping (String) -> Void) {
        // UNUserNotificationCenter throws outside a real .app bundle.
        guard Bundle.main.bundleURL.pathExtension == "app", Bundle.main.bundleIdentifier != nil else { done("unknown"); return }
        UNUserNotificationCenter.current().getNotificationSettings { s in
            switch s.authorizationStatus {
            case .authorized, .provisional, .ephemeral: done("on")
            case .denied: done("off")
            default: done("not set up")
            }
        }
    }

    /// Reads everything again, off the main thread; Settings redraws only when something changed.
    static func refresh() {
        if refreshing { again = true; return }
        refreshing = true
        refreshedAt = Date()
        let check = revoked   // only a reading begun after the revoke can judge it
        revoked = []
        let place = fakeStates == nil ? locationState() : ""
        DispatchQueue.global(qos: .userInitiated).async {
            if let f = fakeStates {
                let d = FileManager.default.contents(atPath: f).flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: String]
                DispatchQueue.main.async { took(d ?? [:], check) }
                return
            }
            var d = readFresh() ?? [:]
            d["location"] = place   // Core Location answers this process, not a fresh copy
            if iTermURL != nil { d["automation"] = automation(ask: false) }
            notificationState { n in
                d["notifications"] = n
                DispatchQueue.main.async { took(d, check) }
            }
        }
    }

    private static func took(_ new: [String: String], _ check: Set<String>) {
        refreshedAt = Date()
        let before = all()
        let old = states
        states.merge(new) { $1 }
        for (id, s) in states where s == "on" { pending[id] = nil }
        for id in stuck where states[id] != "on" { stuck.remove(id) }
        for p in list where check.contains(p.id) && new[p.id] == "on" {
            dlog("verdict=permission_revoke_failed id=\(p.id) error=still_granted")
            stuck.insert(p.id)
            openPane(p)
        }
        pending = pending.filter { -$0.value.timeIntervalSinceNow < 180 }
        refreshing = false
        let moved = states.filter { old[$0.key] != nil && old[$0.key] != $0.value }
        if !moved.isEmpty { dlog("verdict=permission_changed " + moved.sorted { $0.key < $1.key }.map { "\($0.key)=\($0.value.replacingOccurrences(of: " ", with: "_"))" }.joined(separator: " ")) }
        if moved["location"] != nil || fakeStates != nil { GeoBridge.shared.accessChanged() }
        // The driver keeps what it was told when it started.
        if moved["accessibility"] != nil || moved["screen"] != nil { MacComputer.shared.restartForPermissions() }
        if all() != before { AmuxDesktop.delegate.settingsChanged() }
        if again { again = false; refresh() }
        watch()
        if !setUpRan, !new.isEmpty { setUpRan = true; setUp() }
    }

    private static func locationState() -> String {
        switch GeoBridge.shared.access {
        case .on: return "on"
        case .off: return "off"
        case .ask: return "not set up"
        }
    }

    /// The page's location requests go through the app's own permission (GeoBridge.swift).
    private static func startLocation() {
        let g = GeoBridge.shared
        g.isOwnPage = { AmuxDesktop.delegate.isSavedServer($0) }
        g.switchedOn = { AmuxDesktop.delegate.config.location ?? true }
        g.offMessage = "Location is off for \(appName). Turn it on in Settings > This Mac > Permissions"
        g.beforeAsking = { activateApp() }
        g.onChange = { refresh() }
        guard desktopTestMode else { return }
        g.testAccess = { states["location"] == "on" ? .on : states["location"] == "off" ? .off : .ask }
        let f = (env["AMUX_DESKTOP_TEST_LOCATION"] ?? "").split(separator: ",").compactMap { Double($0) }
        if f.count == 3 {
            g.testFix = CLLocation(coordinate: .init(latitude: f[0], longitude: f[1]), altitude: 0, horizontalAccuracy: f[2], verticalAccuracy: -1, timestamp: Date(timeIntervalSinceNow: 86_400))
        }
    }

    /// While a switch waits on System Settings, look every 2 s, so it follows the owner's click.
    private static func watch() {
        let need = !pending.isEmpty || !stuck.isEmpty
        if need, timer == nil {
            timer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { _ in refresh() }
        } else if !need { timer?.invalidate(); timer = nil }
    }

    /// Settings can be changed in System Settings too: look again whenever amux comes back to the front.
    static func start() {
        startLocation()
        NotificationCenter.default.addObserver(forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main) { _ in refresh() }
        refresh()
    }

    // ── Changing ──

    static func set(_ id: String, _ on: Bool) {
        guard let p = list.first(where: { $0.id == id }) else { dlog("verdict=permission_unknown id=\(id)"); return }
        dlog("verdict=permission_turn_\(on ? "on" : "off") id=\(id)")
        if on { stuck.remove(id); turnOn(p) } else { pending[id] = nil; turnOff(p) }
        // Off answers when macOS has: redrawing now would flick the switch back on.
        if on || p.service.isEmpty { AmuxDesktop.delegate.settingsChanged() }
        watch()
    }

    /// `step` is set while the first launch asks for everything: it runs when this one is
    /// answered, and a No then leaves System Settings closed.
    private static func turnOn(_ p: MacPermission, step: (() -> Void)? = nil) {
        if p.id == "location" { AmuxDesktop.delegate.setLocation(true) }
        if p.id == "notifications" { AmuxDesktop.delegate.setNotifications(true, source: "permissions") }
        if states[p.id] == "on" { step?(); return }
        pending[p.id] = Date()
        let fresh = states[p.id] == "not set up"
        if desktopTestMode { dlog("verdict=permission_ask_skipped id=\(p.id) reason=test_copy pane=\(p.pane)"); step?(); return }
        // macOS asks once per permission; after that only System Settings can turn it on.
        let answered: (Bool) -> Void = { ok in DispatchQueue.main.async { if !ok, step == nil { openPane(p) }; refresh(); step?() } }
        switch p.id {
        case "accessibility":
            _ = AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary)
            if let step { whenBack(p, step) } else { openPane(p) }
        case "screen":
            _ = CGRequestScreenCaptureAccess()
            if let step { whenBack(p, step) } else { openPane(p) }
        case "microphone" where fresh: AVCaptureDevice.requestAccess(for: .audio, completionHandler: answered)
        case "camera" where fresh: AVCaptureDevice.requestAccess(for: .video, completionHandler: answered)
        case "location" where fresh: GeoBridge.shared.requestAccess(answered)
        case "bluetooth" where fresh:
            asker = CBCentralManager(delegate: nil, queue: .main)   // making one asks
            if let step { poll(120, until: { CBManager.authorization != .notDetermined }, then: step) }
        case "automation" where states[p.id] != "off":
            guard let app = iTermURL else { step?(); return }
            let c = NSWorkspace.OpenConfiguration()
            c.activates = false
            NSWorkspace.shared.openApplication(at: app, configuration: c) { _, _ in
                DispatchQueue.global(qos: .userInitiated).async { answered(automation(ask: true) == "on") }
            }
        case "notifications" where fresh:
            UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { ok, _ in answered(ok) }
        default:
            openPane(p)
            if let step { whenBack(p, step) }
        }
    }

    // ── First launch ──

    private static var setUpRan = false
    /// The ones macOS answers in place come first; the three it sends you to System Settings for
    /// come last. Notifications are not here: every launch asks for them until they are answered.
    private static let setUpOrder = ["location", "microphone", "camera", "bluetooth", "automation", "accessibility", "screen", "fulldisk"]
    private static let settingsOnly: Set<String> = ["accessibility", "screen", "fulldisk"]

    private static func setUp() {
        // A development or test copy leaves the owner's screen alone.
        let testing = desktopTestMode && env["AMUX_DESKTOP_TEST_PERMISSION_SETUP"] == "1"
        guard testing || (!desktopTestMode && Bundle.main.bundleIdentifier == "com.amux.desktop") else { return }
        let asked = Set(AmuxDesktop.delegate.config.permissionsAsked ?? [])
        let todo = setUpOrder.filter { id in
            guard !asked.contains(id), id != "automation" || iTermURL != nil || testing else { return false }
            let s = states[id] ?? "unknown"
            return s == "not set up" || (s == "off" && settingsOnly.contains(id)) || (s == "unknown" && id == "automation")
        }
        // Already answered counts as asked: turning one off later must not bring its question back.
        AmuxDesktop.delegate.permissionsAsked(setUpOrder.filter { !todo.contains($0) })
        guard !todo.isEmpty else { return }
        dlog("verdict=permission_setup_started ids=\(todo.joined(separator: ","))")
        let names = todo.compactMap { id in list.first { $0.id == id }?.name }
        let a = NSAlert()
        a.messageText = "Set up \(appName)'s permissions"
        a.informativeText = "macOS will now ask about each of these, one at a time:\n\n" + names.joined(separator: "\n")
            + "\n\nYou can turn any of them on or off later in Settings > This Mac > Permissions."
        a.addButton(withTitle: "Continue")
        if !testing, let w = NSApp.keyWindow ?? AmuxDesktop.delegate.controllers.first(where: { $0.window?.isVisible == true })?.window {
            a.beginSheetModal(for: w) { _ in setUpNext(todo) }
        } else { setUpNext(todo) }
    }

    private static func setUpNext(_ left: [String]) {
        guard let id = left.first, let p = list.first(where: { $0.id == id }) else {
            dlog("verdict=permission_setup_done")
            refresh()
            return
        }
        // Kept as each question is shown, so quitting halfway carries on from the next one.
        AmuxDesktop.delegate.permissionsAsked([id])
        dlog("verdict=permission_setup_step id=\(id)")
        var ran = false
        turnOn(p) { if !ran { ran = true; DispatchQueue.main.async { setUpNext(Array(left.dropFirst())) } } }
    }

    /// Granted, or the person is back in amux from System Settings, or a minute went by.
    private static func whenBack(_ p: MacPermission, _ then: @escaping () -> Void) {
        var left = false
        poll(60, until: {
            if !NSApp.isActive { left = true }
            return readHere()[p.id] == "on" || (left && NSApp.isActive)
        }, then: then)
    }

    private static func poll(_ limit: Double, until: @escaping () -> Bool, then: @escaping () -> Void) {
        let end = Date().addingTimeInterval(limit)
        Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { t in
            guard until() || Date() > end else { return }
            t.invalidate()
            refresh()
            then()
        }
    }

    private static func turnOff(_ p: MacPermission) {
        if p.id == "notifications" { AmuxDesktop.delegate.setNotifications(false, source: "permissions"); return }
        if p.id == "location" { AmuxDesktop.delegate.setLocation(false); return }
        // The bundle id is what keeps this to amux: with none, tccutil resets every app.
        guard let id = Bundle.main.bundleIdentifier, id.hasPrefix("com.amux.desktop"), !p.service.isEmpty, let tool = tccutil else {
            dlog("verdict=permission_revoke_failed id=\(p.id) reason=no_tool_or_bundle_id")
            AmuxDesktop.delegate.settingsChanged()
            return
        }
        DispatchQueue.global(qos: .userInitiated).async {
            let t = Process(), err = Pipe()
            t.executableURL = URL(fileURLWithPath: tool)
            t.arguments = ["reset", p.service, id]
            t.standardOutput = FileHandle.nullDevice
            t.standardError = err
            var why = ""
            do {
                try t.run()
                why = String(data: err.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
                t.waitUntilExit()
            } catch { why = error.localizedDescription }
            let ok = why.isEmpty && t.terminationStatus == 0
            DispatchQueue.main.async {
                if ok {
                    dlog("verdict=permission_revoked id=\(p.id) service=\(p.service) bundle=\(id)")
                    states[p.id] = "not set up"
                    revoked.insert(p.id)
                } else {
                    dlog("verdict=permission_revoke_failed id=\(p.id) error=\(why.trimmingCharacters(in: .whitespacesAndNewlines))")
                    stuck.insert(p.id)
                    openPane(p)
                }
                refresh()
                AmuxDesktop.delegate.settingsChanged()
            }
        }
    }

    static func openPane(_ p: MacPermission) {
        let at = p.pane.isEmpty ? "x-apple.systempreferences:com.apple.Notifications-Settings.extension"
            : "x-apple.systempreferences:com.apple.preference.security?" + p.pane
        if desktopTestMode { dlog("verdict=permission_pane_skipped id=\(p.id) reason=test_copy"); return }
        if let u = URL(string: at) { NSWorkspace.shared.open(u) }
    }
}

extension AppDelegate {
    /// amux's own Location switch: macOS lets no app take this permission back from itself.
    func setLocation(_ on: Bool) {
        config = loadConfig()
        config.location = on
        saveConfig(config)
        GeoBridge.shared.accessChanged()
    }

    /// Permissions the first launch has asked for, so none is asked for twice.
    func permissionsAsked(_ ids: [String]) {
        config = loadConfig()
        let all = Set(config.permissionsAsked ?? []).union(ids).sorted()
        guard all != config.permissionsAsked else { return }
        config.permissionsAsked = all
        saveConfig(config)
    }
}
