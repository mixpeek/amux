import Cocoa

// The Screens host alone, for tests and the smoothness bench: the same
// ScreensSession the app runs, with made-up pictures unless told otherwise.
//
//   xcrun swiftc -O -parse-as-library -o /tmp/screens-host \
//     desktop/amux-screens-core.swift desktop/test/screens-host.swift
//   /tmp/screens-host https://localhost:18823 <token> [--screen]
//
// Input is printed and never posted, with or without --screen.

final class AnyCert: NSObject, URLSessionDelegate {
    func urlSession(_ s: URLSession, didReceive c: URLAuthenticationChallenge, completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        let local = ["localhost", "127.0.0.1"].contains(c.protectionSpace.host)
        if local, let t = c.protectionSpace.serverTrust { completionHandler(.useCredential, URLCredential(trust: t)) } else { completionHandler(.performDefaultHandling, nil) }
    }
}

@available(macOS 13.0, *)
final class Wire: ScreensWire {
    let task: URLSessionWebSocketTask
    var onText: ((String) -> Void)?, onClose: (() -> Void)?
    init(_ url: String, _ token: String) {
        var r = URLRequest(url: URL(string: url)!)
        r.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
        task = URLSession(configuration: .ephemeral, delegate: AnyCert(), delegateQueue: nil).webSocketTask(with: r)
    }
    func open() { task.resume(); receive() }
    private func receive() {
        task.receive { [weak self] r in
            switch r {
            case .success(let m): if case .string(let s) = m { self?.onText?(s) }; self?.receive()
            case .failure(let e): FileHandle.standardError.write(Data("closed: \(e.localizedDescription)\n".utf8)); self?.onClose?()
            }
        }
    }
    func send(text: String) { task.send(.string(text)) { _ in } }
    func send(data: Data) { task.send(.data(data)) { _ in } }
    func close() { task.cancel(with: .normalClosure, reason: nil) }
}

@main
struct Main {
    static var open: [Any] = []
    static func main() {
        setbuf(stdout, nil)
        guard #available(macOS 13.0, *), CommandLine.arguments.count >= 3 else { print("usage: screens-host <server> <token> [--screen]"); exit(2) }
        let base = CommandLine.arguments[1].replacingOccurrences(of: "http", with: "ws"), token = CommandLine.arguments[2]
        let test = !CommandLine.arguments.contains("--screen")
        let control = Wire(base + "/api/screens/host", token)
        control.onClose = { exit(1) }
        control.onText = { t in
            guard let m = (try? JSONSerialization.jsonObject(with: Data(t.utf8))) as? [String: Any], m["t"] as? String == "open", let id = m["session"] as? String else { return }
            let w = Wire(base + "/api/screens/host/session?id=" + id, token)
            let s = ScreensSession(wire: w, options: .init(test: test, canControl: { true }, log: { print($0) }))
            s.input.instead = { e in
                let code = e.getIntegerValueField(.keyboardEventKeycode)
                print("input type=\(e.type.rawValue) x=\(Int(e.location.x)) y=\(Int(e.location.y)) key=\(code) flags=\(e.flags.rawValue & 0xff0000) clicks=\(e.getIntegerValueField(.mouseEventClickState))")
            }
            w.onText = { s.received($0) }
            w.onClose = { s.end("viewer closed") }
            open.append((s, w))
            w.open(); s.start()
        }
        ScreensEncoder.keepWarm(true)
        control.open()
        control.send(text: "{\"t\":\"hello\",\"id\":\"mac-bench\",\"name\":\"Bench Mac\",\"os\":\"mac\",\"enabled\":true,\"capture\":true,\"control\":true}")
        Timer.scheduledTimer(withTimeInterval: 8, repeats: true) { _ in control.send(text: "{\"t\":\"ping\"}") }
        // What turns a picture's capture time into the time of day, for the bench.
        print("ready epoch=\(Date().timeIntervalSince1970 * 1000 - screensNow())")
        RunLoop.main.run()
    }
}
