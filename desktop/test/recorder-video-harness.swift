// The native recorder with a picture, from the command line, for
// recorder-video-e2e.py: the same writers, pieces, manifest, recovery and
// upload the app runs. The sound is beeps on the wall-clock second and the
// picture is a drawn clock (StandInPicture): no microphone and no screen.
//
//   harness --server URL --token T [--sources beep,beep2] --plan "0:add,20:drop,60:stop"
//   harness --server URL --token T --recover
//
// Steps (seconds after the start): add, still, refused, move, drop, pause,
// resume, sleep (3 s), stop. Prints one JSON line per step, then waits until
// nothing is left to upload (--wait N seconds) and exits.

import AppKit
import Foundation

final class TestHost: NSObject, RecorderHost, URLSessionDelegate {
    let server: URL
    let token: String?
    init(_ s: URL, _ t: String?) { server = s; token = t }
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

func arg(_ k: String) -> String? {
    let a = CommandLine.arguments
    guard let i = a.firstIndex(of: k), i + 1 < a.count else { return nil }
    return a[i + 1]
}

@main
struct Main {
    static func main() {
        guard #available(macOS 13.0, *) else { exit(2) }
        setvbuf(stdout, nil, _IOLBF, 0)
        let r = NativeRecorder.shared
        let host = TestHost(URL(string: arg("--server")!)!, arg("--token"))
        let say = { (step: String, extra: [String: Any]) in
            var st = r.status()
            st.removeValue(forKey: "inputs")
            st["step"] = step
            for (k, v) in extra { st[k] = v }
            if let d = try? JSONSerialization.data(withJSONObject: st, options: [.sortedKeys]), let s = String(data: d, encoding: .utf8) { print(s) }
        }
        let drain = {
            let until = Date().addingTimeInterval(Double(arg("--wait") ?? "60") ?? 60)
            Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { _ in
                if r.spooledIDs().isEmpty || Date() > until { say("end", [:]); exit(0) }
                r.ship()
            }
        }
        r.recoverInterrupted()
        r.startShipping(host: host)
        if CommandLine.arguments.contains("--recover") { drain(); RunLoop.main.run() }
        if let e = r.start(sources: (arg("--sources") ?? "beep,beep2").split(separator: ",").map(String.init)) { print("{\"error\":\"\(e)\"}"); exit(1) }
        say("start", [:])
        let stand = StandInPicture()
        for step in (arg("--plan") ?? "").split(separator: ",") {
            let p = step.split(separator: ":")
            let op = String(p[1])
            DispatchQueue.main.asyncAfter(deadline: .now() + (Double(p[0]) ?? 0)) {
                var took = Date()
                switch op {
                case "add", "still", "refused", "move":
                    let e = r.addVideo(ScreenRecOptions(mode: op == "add" ? "display" : op, fps: 15), source: stand)
                    if let e = e { say(op, ["refused": e]); return }
                case "drop": r.dropVideo()
                case "pause": r.pause()
                case "resume": r.resume()
                case "sleep": r.simulateSleep(3)
                case "stop": took = Date(); r.stop()
                default: break
                }
                say(op, ["took_ms": Int(Date().timeIntervalSince(took) * 1000)])
                if op == "stop" { drain() }
            }
        }
        Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in if r.isActive { say("tick", [:]) } }
        RunLoop.main.run()
    }
}
