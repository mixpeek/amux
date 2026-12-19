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
import HealthKit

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
        pollHealth()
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

    /// Apple Health e2e (AMUX-8650): health.json holds {"action": "enable" |
    /// "seed" | "sync" | "status", "steps": [n, ...]}; the result goes to
    /// health-out.json as HealthSync's status plus `seeded` ids.
    private func pollHealth() {
        let cmd = dir.appendingPathComponent("health.json")
        guard let data = try? Data(contentsOf: cmd),
              let req = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return }
        try? FileManager.default.removeItem(at: cmd)
        let out = dir.appendingPathComponent("health-out.json")
        Task { @MainActor in
            let sync = HealthSync.shared
            var body: [String: Any] = ["action": req["action"] as? String ?? ""]
            switch req["action"] as? String {
            case "enable":
                sync.setEnabled(true)
            case "seed":
                let now = Date()
                let steps = (req["steps"] as? [Double]) ?? [1000]
                let objs: [HKSample] = steps.enumerated().map { i, n in
                    let start = now.addingTimeInterval(Double(-3600 * (i + 1)))
                    return HKQuantitySample(type: HKQuantityType(.stepCount), quantity: HKQuantity(unit: .count(), doubleValue: n),
                                            start: start, end: start.addingTimeInterval(600))
                } + [HKQuantitySample(type: HKQuantityType(.heartRate),
                                      quantity: HKQuantity(unit: HKUnit.count().unitDivided(by: .minute()), doubleValue: 61),
                                      start: now.addingTimeInterval(-120), end: now.addingTimeInterval(-120)),
                     HKQuantitySample(type: HKQuantityType(.bloodGlucose), quantity: HKQuantity(unit: HKUnit(from: "mg/dL"), doubleValue: 92),
                                      start: now.addingTimeInterval(-300), end: now.addingTimeInterval(-300)),
                     // Older than a year: read too, since weight is not written all day.
                     HKQuantitySample(type: HKQuantityType(.bodyMass), quantity: HKQuantity(unit: .gramUnit(with: .kilo), doubleValue: 70),
                                      start: now.addingTimeInterval(-800 * 86_400), end: now.addingTimeInterval(-800 * 86_400)),
                     HKCategorySample(type: HKCategoryType(.sleepAnalysis), value: HKCategoryValueSleepAnalysis.asleepDeep.rawValue,
                                      start: now.addingTimeInterval(-30_000), end: now.addingTimeInterval(-26_400)),
                     HKCategorySample(type: HKCategoryType(.headache), value: HKCategoryValueSeverity.mild.rawValue,
                                      start: now.addingTimeInterval(-7200), end: now.addingTimeInterval(-3600))]
                // A long history: `heart` readings over the past 300 days, more
                // than one read page, the shape that crashed the app (2026-12-19).
                let heart = (req["heart"] as? Int) ?? 0
                let unit = HKUnit.count().unitDivided(by: .minute())
                let many: [HKSample] = (0..<heart).map { i in
                    let at = now.addingTimeInterval(-Double(i + 1) * (300 * 86_400 / Double(max(heart, 1))))
                    return HKQuantitySample(type: HKQuantityType(.heartRate), quantity: HKQuantity(unit: unit, doubleValue: 55 + Double(i % 40)),
                                            start: at, end: at)
                }
                if heart > 0 {
                    do {
                        for chunk in stride(from: 0, to: many.count, by: 1000) {
                            try await sync.store.save(Array(many[chunk..<min(chunk + 1000, many.count)]))
                        }
                        body["seeded"] = many.map { $0.uuid.uuidString }
                    } catch { body["error"] = "seed: \(error.localizedDescription)" }
                    break
                }
                do {
                    try await sync.store.save(objs)
                    body["seeded"] = objs.map { $0.uuid.uuidString }
                } catch { body["error"] = "seed: \(error.localizedDescription)" }
            case "sync":
                await sync.sync(why: "simtest")
            default:
                break
            }
            body["status"] = sync.status
            let d = (try? JSONSerialization.data(withJSONObject: body)) ?? Data("{}".utf8)
            try? d.write(to: out, options: .atomic)
        }
    }
}
#endif