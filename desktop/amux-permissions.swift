import Cocoa
import AVFoundation
import CoreBluetooth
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
// - Notifications have no revoke, so that switch is amux's own notifications
//   setting together with what macOS allows.
// - What macOS says is read in a fresh copy of this binary (`probe`): a running
//   process keeps some old answers (Screen Recording) until it is reopened.
//
// Verdicts: permission_turn_on, permission_turn_off, permission_revoked,
// permission_revoke_failed, permission_changed, permission_probe_failed.

struct MacPermission {
    let id: String, name: String, why: String
    /// tccutil's name for it, and its page under Privacy & Security. Empty for Notifications.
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
        DispatchQueue.global(qos: .userInitiated).async {
            if let f = fakeStates {
                let d = FileManager.default.contents(atPath: f).flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: String]
                DispatchQueue.main.async { took(d ?? [:], check) }
                return
            }
            var d = readFresh() ?? [:]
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
        // The driver keeps what it was told when it started.
        if moved["accessibility"] != nil || moved["screen"] != nil { MacComputer.shared.restartForPermissions() }
        if all() != before { AmuxDesktop.delegate.settingsChanged() }
        if again { again = false; refresh() }
        watch()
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

    private static func turnOn(_ p: MacPermission) {
        if p.id == "notifications" { AmuxDesktop.delegate.setNotifications(true, source: "permissions") }
        if states[p.id] == "on" { return }
        pending[p.id] = Date()
        let fresh = states[p.id] == "not set up"
        if desktopTestMode { dlog("verdict=permission_ask_skipped id=\(p.id) reason=test_copy pane=\(p.pane)"); return }
        // macOS asks once per permission; after that only System Settings can turn it on.
        let answered: (Bool) -> Void = { ok in DispatchQueue.main.async { if ok { refresh() } else { openPane(p); refresh() } } }
        switch p.id {
        case "accessibility":
            _ = AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary)
            openPane(p)
        case "screen":
            _ = CGRequestScreenCaptureAccess()
            openPane(p)
        case "microphone" where fresh: AVCaptureDevice.requestAccess(for: .audio, completionHandler: answered)
        case "camera" where fresh: AVCaptureDevice.requestAccess(for: .video, completionHandler: answered)
        case "bluetooth" where fresh: asker = CBCentralManager(delegate: nil, queue: .main)   // making one asks
        case "automation" where states[p.id] != "off":
            guard let app = iTermURL else { return }
            let c = NSWorkspace.OpenConfiguration()
            c.activates = false
            NSWorkspace.shared.openApplication(at: app, configuration: c) { _, _ in
                DispatchQueue.global(qos: .userInitiated).async { answered(automation(ask: true) == "on") }
            }
        case "notifications" where fresh:
            UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { ok, _ in answered(ok) }
        default: openPane(p)
        }
    }

    private static func turnOff(_ p: MacPermission) {
        if p.id == "notifications" { AmuxDesktop.delegate.setNotifications(false, source: "permissions"); return }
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
