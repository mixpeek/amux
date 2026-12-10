// Drives the Mac app's screen recorder (desktop/amux-screenrec-core.swift)
// from the command line, for screenrec-e2e.py: the same engine, writer and
// upload the app uses, run by a process that holds this Mac's Screen
// Recording permission without a test copy of the app needing its own grant.
//
//   screenrec-harness --mode window|region|display --seconds 10 --server URL
//                     [--token T] [--rect x,y,w,h] [--tone] [--mic]
//
// window: records a small window this harness opens and animates.
// --tone: plays a quiet 440 Hz tone through the Mac's output with afplay (a
// separate process, so it is the "other side of a call", not this one).
// Prints one JSON line: the recorder's status after the upload.

import AppKit
import Foundation

final class TestHost: NSObject, RecorderHost, URLSessionDelegate {
    let server: URL
    let token: String?
    init(server: URL, token: String?) { self.server = server; self.token = token }
    var recorderServer: URL? { server }
    func recorderToken(_ go: @escaping (String?) -> Void) { go(token) }
    func recorderSessionDelegate() -> URLSessionDelegate? { self }
    // The private test server's certificate is self-signed.
    func urlSession(_ s: URLSession, didReceive ch: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        if let t = ch.protectionSpace.serverTrust { completionHandler(.useCredential, URLCredential(trust: t)) }
        else { completionHandler(.performDefaultHandling, nil) }
    }
}

final class Swatch: NSView {
    var n = 0
    override func draw(_ r: NSRect) {
        NSColor(hue: CGFloat(n % 60) / 60, saturation: 0.7, brightness: 0.9, alpha: 1).setFill()
        bounds.fill()
        ("amux screen recording test \(n)" as NSString).draw(at: NSPoint(x: 12, y: 12),
            withAttributes: [.font: NSFont.systemFont(ofSize: 18, weight: .bold), .foregroundColor: NSColor.black])
    }
}

func arg(_ k: String) -> String? {
    let a = CommandLine.arguments
    guard let i = a.firstIndex(of: k), i + 1 < a.count else { return nil }
    return a[i + 1]
}
func flag(_ k: String) -> Bool { CommandLine.arguments.contains(k) }

func writeTone(_ url: URL, seconds: Double) {
    let sr = 48_000, n = Int(Double(sr) * seconds)
    var d = Data()
    func u32(_ v: UInt32) { var x = v.littleEndian; d.append(Data(bytes: &x, count: 4)) }
    func u16(_ v: UInt16) { var x = v.littleEndian; d.append(Data(bytes: &x, count: 2)) }
    d.append("RIFF".data(using: .ascii)!); u32(UInt32(36 + n * 2)); d.append("WAVEfmt ".data(using: .ascii)!)
    u32(16); u16(1); u16(1); u32(UInt32(sr)); u32(UInt32(sr * 2)); u16(2); u16(16)
    d.append("data".data(using: .ascii)!); u32(UInt32(n * 2))
    for i in 0..<n { u16(UInt16(bitPattern: Int16(sin(Double(i) * 2 * .pi * 440 / Double(sr)) * 12_000))) }
    try? d.write(to: url)
}

@main
struct Main {
    static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        guard #available(macOS 13.0, *) else { print("{\"error\":\"needs macOS 13\"}"); exit(2) }
        let mode = arg("--mode") ?? "display"
        let seconds = Double(arg("--seconds") ?? "10") ?? 10
        guard let server = URL(string: arg("--server") ?? "") else { print("{\"error\":\"--server required\"}"); exit(2) }
        let host = TestHost(server: server, token: arg("--token"))
        let r = ScreenRecorder.shared
        r.host = host
        var o = ScreenRecOptions(mode: mode)
        o.mic = flag("--mic")
        o.system = true
        if let p = arg("--rect")?.split(separator: ",").compactMap({ Double($0) }), p.count == 4 {
            o.rect = CGRect(x: p[0], y: p[1], width: p[2], height: p[3])
        }
        var win: NSWindow?
        var swatch: Swatch?
        if mode == "window" {
            let w = NSWindow(contentRect: NSRect(x: -3000, y: -3000, width: 480, height: 270), styleMask: [.borderless], backing: .buffered, defer: false)
            w.title = "amux screenrec test"
            let v = Swatch(frame: NSRect(x: 0, y: 0, width: 480, height: 270))
            w.contentView = v
            w.orderFrontRegardless()
            win = w; swatch = v
            Timer.scheduledTimer(withTimeInterval: 1.0 / 15, repeats: true) { _ in v.n += 1; v.needsDisplay = true }
        }
        var tone: Process?
        let emit: ([String: Any]) -> Void = { extra in
            var st = r.status()
            for (k, v) in extra { st[k] = v }
            if let d = try? JSONSerialization.data(withJSONObject: st, options: [.sortedKeys]), let s = String(data: d, encoding: .utf8) { print(s) }
            fflush(stdout)
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
            o.windowID = win.map { UInt32($0.windowNumber) }
            r.start(o) { err in
                if let e = err { emit(["start_error": e]); exit(1) }
                if flag("--tone") {
                    let wav = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("amux-screenrec-tone-\(getpid()).wav")
                    writeTone(wav, seconds: seconds)
                    let p = Process()
                    p.executableURL = URL(fileURLWithPath: "/usr/bin/afplay")
                    p.arguments = ["-v", arg("--tone-volume") ?? "0.15", wav.path]
                    try? p.run()
                    tone = p
                }
                DispatchQueue.main.asyncAfter(deadline: .now() + seconds) {
                    tone?.terminate()
                    r.stop { file in
                        guard file != nil else { emit(["stop_error": r.lastError ?? "no file"]); exit(1) }
                        r.ship { emit(["window_title": win?.title ?? "", "swatch_frames": swatch?.n ?? 0]); exit(r.lastSaved == nil ? 1 : 0) }
                    }
                }
            }
        }
        app.run()
    }
}
