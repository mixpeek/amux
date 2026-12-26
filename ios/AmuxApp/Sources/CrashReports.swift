import Foundation
import MetricKit
import os

private let log = Logger(subsystem: "io.amux.app", category: "CrashReports")

/// The app's own crashes, hangs and kills, sent to the owner's amux server.
///
/// A crash in the native app left nothing on the server: the page's beacons
/// stop with the process, and iOS keeps the report on the phone (owner,
/// 2026-12-19: "amux ios keeps crashing", found only by matching page reloads
/// to the time Health sync was turned on). iOS hands the app its crash and
/// hang reports, and counts of memory and watchdog kills that leave no report,
/// through MetricKit on a later launch. Each goes to POST /api/client-debug as
/// `ios-crash`, `ios-hang` or `ios-exits`, where the log sweep and
/// `/api/logs/analyze` see it.
final class CrashReports: NSObject, MXMetricManagerSubscriber {
    static let shared = CrashReports()

    func start() {
        MXMetricManager.shared.add(self)
        // Reports that arrived before this launch subscribed.
        didReceive(MXMetricManager.shared.pastDiagnosticPayloads)
    }

    func didReceive(_ payloads: [MXDiagnosticPayload]) {
        for p in payloads {
            for c in p.crashDiagnostics ?? [] {
                send(["kind": "ios-crash", "verdict": "ios_app_crashed",
                      "exception_type": c.exceptionType?.intValue ?? -1, "signal": c.signal?.intValue ?? -1,
                      "termination": c.terminationReason ?? "", "version": c.applicationVersion,
                      "at": p.timeStampEnd.timeIntervalSince1970,
                      "stack": Self.clip(c.callStackTree.jsonRepresentation())])
            }
            for h in p.hangDiagnostics ?? [] {
                send(["kind": "ios-hang", "verdict": "ios_app_hung",
                      "hang": h.hangDuration.converted(to: .seconds).value, "version": h.applicationVersion,
                      "at": p.timeStampEnd.timeIntervalSince1970,
                      "stack": Self.clip(h.callStackTree.jsonRepresentation())])
            }
        }
    }

    /// Kills that leave no crash report: memory limit and watchdog, by day.
    func didReceive(_ payloads: [MXMetricPayload]) {
        for p in payloads {
            sendUsage(p)
            guard let e = p.applicationExitMetrics else { continue }
            let fg = e.foregroundExitData, bg = e.backgroundExitData
            let killed = fg.cumulativeMemoryResourceLimitExitCount + fg.cumulativeAppWatchdogExitCount
                + fg.cumulativeAbnormalExitCount + bg.cumulativeMemoryResourceLimitExitCount
                + bg.cumulativeAppWatchdogExitCount + bg.cumulativeAbnormalExitCount
                + bg.cumulativeMemoryPressureExitCount
            guard killed > 0 else { continue }
            send(["kind": "ios-exits", "verdict": "ios_app_killed",
                  "fg_memory": fg.cumulativeMemoryResourceLimitExitCount, "fg_watchdog": fg.cumulativeAppWatchdogExitCount,
                  "fg_abnormal": fg.cumulativeAbnormalExitCount, "bg_memory": bg.cumulativeMemoryResourceLimitExitCount,
                  "bg_watchdog": bg.cumulativeAppWatchdogExitCount, "bg_abnormal": bg.cumulativeAbnormalExitCount,
                  "bg_memory_pressure": bg.cumulativeMemoryPressureExitCount,
                  "from": p.timeStampBegin.timeIntervalSince1970, "to": p.timeStampEnd.timeIntervalSince1970])
        }
    }

    /// What the app cost the phone over that day, as iOS measured it. It covers the
    /// app's own process; the page's half is its `page-vitals` beacon (app.js).
    private func sendUsage(_ p: MXMetricPayload) {
        var b: [String: Any] = ["kind": "ios-usage", "verdict": "ios_app_usage", "version": p.latestApplicationVersion,
                                "from": p.timeStampBegin.timeIntervalSince1970, "to": p.timeStampEnd.timeIntervalSince1970]
        if let t = p.applicationTimeMetrics {
            b["front_s"] = t.cumulativeForegroundTime.converted(to: .seconds).value
            b["background_s"] = t.cumulativeBackgroundTime.converted(to: .seconds).value
        }
        if let c = p.cpuMetrics { b["cpu_s"] = c.cumulativeCPUTime.converted(to: .seconds).value }
        if let m = p.memoryMetrics { b["peak_memory_mb"] = m.peakMemoryUsage.converted(to: .megabytes).value }
        if let n = p.networkTransferMetrics {
            b["wifi_down_mb"] = n.cumulativeWifiDownload.converted(to: .megabytes).value
            b["cellular_down_mb"] = n.cumulativeCellularDownload.converted(to: .megabytes).value
        }
        send(b)
    }

    private static func clip(_ d: Data) -> String {
        String(decoding: d.prefix(24_000), as: UTF8.self)
    }

    private func send(_ body: [String: Any]) {
        var b = body
        b["measured"] = true
        b["n_considered"] = 1
        log.log(level: b["kind"] as? String == "ios-usage" ? .info : .error, "\(String(describing: b["verdict"] ?? ""), privacy: .public)")
        guard let server = AmuxStore.serverURL else { return }
        Task {
            do { _ = try await AmuxClient.postJSON(path: "api/client-debug", body: b, server: server) }
            catch { log.error("crash report not sent: \(error.localizedDescription, privacy: .public)") }
        }
    }
}
