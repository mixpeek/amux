import Cocoa
import CryptoKit

// Screens: this Mac offered to the owner's other devices (docs/design/screens.md).
//
// Off until the owner turns it on: Settings > This Mac, the Screens tab in this
// app, or the menu bar. While it is on the app keeps one web socket open to the
// server saying so (GET /api/screens/host); for each viewer the server asks for
// it, and the app dials a second one that carries that session.
//
// While somebody is watching, the menu bar says so and can end it. macOS shows
// its own recording indicator as well.

/// A web socket that a session writes to. URLSession keeps the order of sends.
@available(macOS 13.0, *)
final class ScreensSocket: NSObject, ScreensWire {
    let task: URLSessionWebSocketTask
    private let session: URLSession
    var onText: ((String) -> Void)?
    var onClose: ((String) -> Void)?
    private var closed = false
    private let lock = NSLock()

    init(_ req: URLRequest) {
        let c = URLSessionConfiguration.ephemeral
        c.networkServiceType = .responsiveData
        c.waitsForConnectivity = false
        session = URLSession(configuration: c, delegate: ServerTrustDelegate(), delegateQueue: nil)
        task = session.webSocketTask(with: req)
        task.maximumMessageSize = 4 << 20
        super.init()
    }
    func open() { task.resume(); receive() }
    private func receive() {
        task.receive { [weak self] r in
            guard let self = self else { return }
            switch r {
            case .success(.string(let s)): self.onText?(s); self.receive()
            case .success: self.receive()
            case .failure(let e): self.gone(e.localizedDescription)
            }
        }
    }
    private func gone(_ why: String) {
        lock.lock(); let first = !closed; closed = true; lock.unlock()
        guard first else { return }
        session.finishTasksAndInvalidate()
        onClose?(why)
    }
    func send(text: String) { task.send(.string(text)) { [weak self] e in if let e = e { self?.gone(e.localizedDescription) } } }
    func send(data: Data) { task.send(.data(data)) { [weak self] e in if let e = e { self?.gone(e.localizedDescription) } } }
    /// What was already sent goes out first: the last message says why it ended.
    func close() { DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) { self.task.cancel(with: .normalClosure, reason: nil); self.gone("closed") } }
}

final class MacScreens {
    static let shared = MacScreens()
    private var on = false
    private var gen = 0, failures = 0
    private var control: AnyObject?          // ScreensSocket (macOS 13)
    private var ping: Timer?
    private var lastHello = ""
    private(set) var connected = false
    /// Open sessions: id -> (session, who is watching).
    private var sessions: [String: (AnyObject, String)] = [:]

    static var supported: Bool { if #available(macOS 13.0, *) { return true } else { return false } }
    var capture: Bool { CGPreflightScreenCaptureAccess() }
    var viewers: [String] { sessions.values.map { $0.1 } }

    /// One line for Settings, the tab and the menu.
    var stateLine: String {
        if !Self.supported { return "Needs macOS 13 or later" }
        if !on { return "Off" }
        if !capture { return "On, needs Screen Recording" }
        if !connected { return "On, not connected to the server yet" }
        if !viewers.isEmpty { return "Being viewed from " + viewers.joined(separator: ", ") }
        return AXIsProcessTrusted() ? "On: open it from any of your devices" : "On, to watch only. Allow Accessibility to control it"
    }

    func apply(_ want: Bool) {
        guard Self.supported, want != on else { return }
        on = want
        gen += 1
        dlog("verdict=screens_switched on=\(want ? 1 : 0) capture=\(capture ? 1 : 0) control=\(AXIsProcessTrusted() ? 1 : 0)")
        if want {
            // Turning it on is the moment to ask macOS, once each.
            if !desktopTestQuiet && !capture { _ = CGRequestScreenCaptureAccess() }
            if !desktopTestQuiet && !AXIsProcessTrusted() {
                _ = AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary)
            }
            if #available(macOS 13.0, *) { ScreensEncoder.keepWarm(true) }
            connect(gen)
        } else {
            if #available(macOS 13.0, *) { ScreensEncoder.keepWarm(false) }
             disconnectAll("screens_off"); drop() }
    }

    /// Ends every session now; Screens stays on.
    func disconnectAll(_ why: String) {
        if #available(macOS 13.0, *) {
            for (_, (s, _)) in sessions {
                (s as? Live)?.wire.send(text: "{\"t\":\"error\",\"code\":\"stopped_by_owner\",\"error\":\"Someone at that Mac ended the session.\"}")
                (s as? Live)?.session.end(why)
            }
        }
    }

    private func drop() {
        ping?.invalidate(); ping = nil
        connected = false; lastHello = ""
        if #available(macOS 13.0, *) { (control as? ScreensSocket)?.close() }
        control = nil
    }

    /// The same Mac keeps its name across restarts; a development copy has its own.
    private static let id: String = {
        let e = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("IOPlatformExpertDevice"))
        defer { IOObjectRelease(e) }
        let uuid = IORegistryEntryCreateCFProperty(e, "IOPlatformUUID" as CFString, kCFAllocatorDefault, 0)?.takeRetainedValue() as? String ?? Host.current().localizedName ?? "mac"
        let h = SHA256.hash(data: Data((uuid + (Bundle.main.bundleIdentifier ?? "")).utf8)).prefix(8).map { String(format: "%02x", $0) }.joined()
        return "mac-" + h
    }()

    private func hello() -> String {
        let dev = Bundle.main.bundleIdentifier?.hasSuffix(".dev") ?? false
        let locked = (CGSessionCopyCurrentDictionary() as? [String: Any])?["CGSSessionScreenIsLocked"] as? Bool ?? false
        let m: [String: Any] = ["t": "hello", "id": Self.id, "name": (Host.current().localizedName ?? "Mac") + (dev ? " (Amux Dev)" : ""), "os": "mac",
                                "version": Updater.shared.commit, "enabled": on, "capture": capture || desktopTestQuiet, "control": AXIsProcessTrusted(), "locked": locked,
                                "why": capture || desktopTestQuiet ? "" : "Allow Amux under Screen Recording in System Settings on that Mac"]
        return (try? JSONSerialization.data(withJSONObject: m, options: [.sortedKeys])).flatMap { String(data: $0, encoding: .utf8) } ?? "{}"
    }

    private func request(_ path: String, _ token: String) -> URLRequest? {
        guard let base = AmuxDesktop.delegate.serverURL, var c = URLComponents(string: normalized(base.absoluteString) + path) else { return nil }
        c.scheme = c.scheme == "http" ? "ws" : "wss"
        guard let url = c.url else { return nil }
        var r = URLRequest(url: url)
        r.timeoutInterval = 15
        r.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        r.addWebCookies()
        return r
    }

    private func connect(_ g: Int) {
        guard on, g == gen, #available(macOS 13.0, *) else { return }
        AmuxDesktop.delegate.withAPIToken { [weak self] token in
            guard let self = self, g == self.gen else { return }
            guard let token = token, let r = self.request("/api/screens/host", token) else { self.again(g, "no owner token yet (open an amux window)"); return }
            let s = ScreensSocket(r)
            self.control = s
            s.onText = { [weak self] t in DispatchQueue.main.async { self?.heard(t, g, token) } }
            s.onClose = { [weak self] why in DispatchQueue.main.async { self?.again(g, why) } }
            s.open()
            self.lastHello = ""
            self.beat(g)
            self.ping?.invalidate()
            self.ping = Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { [weak self] _ in self?.beat(g) }
        }
    }
    private var beats = 0
    /// Says hello again when anything about this Mac changed (a permission, the
    /// lock), else a ping every other beat.
    private func beat(_ g: Int) {
        guard g == gen, #available(macOS 13.0, *), let s = control as? ScreensSocket else { return }
        beats += 1
        let h = hello()
        if h != lastHello { lastHello = h; s.send(text: h) } else if beats % 2 == 0 { s.send(text: "{\"t\":\"ping\"}") }
        if beats == 1 || h != lastHello { s.send(text: "{\"t\":\"ping\"}") }
    }
    private func again(_ g: Int, _ why: String) {
        guard g == gen, on else { return }
        let was = connected
        drop()
        gen += 1
        failures = was ? 1 : failures + 1
        if was || failures == 1 || failures % 20 == 0 { dlog("verdict=screens_host_disconnected failures=\(failures) why=\(why)") }
        if why.contains("401") { AmuxDesktop.delegate.apiToken = nil }
        let next = gen
        DispatchQueue.main.asyncAfter(deadline: .now() + min(15, 1.0 * Double(failures))) { [weak self] in self?.connect(next) }
        if was { AmuxDesktop.delegate.settingsChanged() }
    }

    private func heard(_ text: String, _ g: Int, _ token: String) {
        guard g == gen, let m = (try? JSONSerialization.jsonObject(with: Data(text.utf8))) as? [String: Any] else { return }
        if !connected { connected = true; failures = 0; dlog("verdict=screens_host_connected"); AmuxDesktop.delegate.settingsChanged() }
        guard m["t"] as? String == "open", let id = m["session"] as? String, !id.isEmpty, id.allSatisfy({ $0.isLetter || $0.isNumber }) else { return }
        open(id, from: m["from"] as? String ?? "a device", token)
    }

    @available(macOS 13.0, *)
    final class Live { let session: ScreensSession, wire: ScreensSocket; init(_ s: ScreensSession, _ w: ScreensSocket) { session = s; wire = w } }

    private func open(_ id: String, from: String, _ token: String) {
        guard #available(macOS 13.0, *), let r = request("/api/screens/host/session?id=" + id, token) else { return }
        let wire = ScreensSocket(r)
        let s = ScreensSession(wire: wire, options: .init(test: desktopTestQuiet, log: { dlog($0) }))
        if desktopTestQuiet { s.input.instead = { dlog("verdict=screens_test_input type=\($0.type.rawValue)") } }
        wire.onText = { s.received($0) }
        wire.onClose = { s.end($0) }
        s.onEnd = { [weak self] _ in DispatchQueue.main.async { self?.sessions[id] = nil; AmuxDesktop.delegate.settingsChanged() } }
        sessions[id] = (Live(s, wire), from)
        dlog("verdict=screens_session_started from=\(from)")
        wire.open()
        s.start()
        AmuxDesktop.delegate.settingsChanged()
    }
}

extension AppDelegate {
    func startScreens() { MacScreens.shared.apply(config.screens ?? false) }

    @objc func toggleScreens(_ sender: Any?) {
        config = loadConfig()
        config.screens = !(config.screens ?? false)
        saveConfig(config)
        MacScreens.shared.apply(config.screens ?? false)
        settingsChanged()
    }
    @objc func endScreens(_ sender: Any?) { MacScreens.shared.disconnectAll("stopped by owner") }
}
