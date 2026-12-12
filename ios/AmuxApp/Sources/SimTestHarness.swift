// A test hook for the iOS simulator only (owner, 2026-12-12: "test it
// yourself on iphone"). Compiled into Debug simulator builds and nothing else,
// so a device or a release build has no such path.
//
// A test writes JavaScript to <app data container>/Documents/simtest/cmd.js
// (`xcrun simctl get_app_container <udid> <bundle id> data`). The app runs it in
// the active page as the body of an async function and writes
// {"ok": true, "value": ...} or {"ok": false, "error": ...} to out.json beside
// it. The script's return value must be JSON (return JSON.stringify(...) when in
// doubt). The Mac app's equivalent is the amux://test/... hook (desktop/test);
// a custom-scheme link here asks "Open in amux?" first, which no test can answer.

#if DEBUG && targetEnvironment(simulator)
import WebKit

final class SimTestHarness {
    static let shared = SimTestHarness()
    private weak var webView: WKWebView?
    private var timer: Timer?
    private var dir: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0].appendingPathComponent("simtest")
    }

    func attach(_ webView: WKWebView) {
        self.webView = webView
        if #available(iOS 16.4, *) { webView.isInspectable = true }
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        if timer == nil {
            timer = Timer.scheduledTimer(withTimeInterval: 0.3, repeats: true) { [weak self] _ in self?.poll() }
        }
    }

    private func poll() {
        let cmd = dir.appendingPathComponent("cmd.js")
        guard let webView, let js = try? String(contentsOf: cmd, encoding: .utf8) else { return }
        try? FileManager.default.removeItem(at: cmd)
        let out = dir.appendingPathComponent("out.json")
        webView.callAsyncJavaScript(js, arguments: [:], in: nil, in: .page) { result in
            var body: [String: Any] = [:]
            switch result {
            case .success(let v):
                body["ok"] = true
                body["value"] = JSONSerialization.isValidJSONObject([v]) ? v : String(describing: v)
            case .failure(let e):
                body["ok"] = false
                body["error"] = String(describing: e)
            }
            let data = (try? JSONSerialization.data(withJSONObject: body)) ?? Data("{\"ok\":false,\"error\":\"unserializable\"}".utf8)
            try? data.write(to: out, options: .atomic)
        }
    }
}
#endif
