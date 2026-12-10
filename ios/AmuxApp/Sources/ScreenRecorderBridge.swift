// The app's side of screen recording (owner, 2026-12-10). The capture itself
// runs in the AmuxBroadcast extension; this file starts it and reports on it.
//
// Bridge contract with the dashboard's Record tab (app.js), handler name
// `amuxScreenRecorder`:
//   page -> app   {op:'pick'}    show the system broadcast picker, amux preselected
//                 {op:'status'}  push status now
//   app -> page   window._iosScreenRecorderStatus({available, state, pending_uploads, last_error})
//                 state is 'idle' or 'recording'.
//
// The picker opens iOS's own broadcast sheet and the recording runs under
// iOS's own red indicator. Neither is hidden or bypassed here.

import ReplayKit
import UIKit
import WebKit
import os.log

private let logger = Logger(subsystem: "io.amux.app", category: "ScreenRecorder")

final class ScreenRecorderBridge: NSObject {
    static let shared = ScreenRecorderBridge()
    weak var webView: WKWebView?
    private var observing = false
    private var draining = false
    private var lastDrainError: String?

    func setUp(webView: WKWebView) {
        self.webView = webView
        guard !observing else { return }
        observing = true
        // The extension posts this when it starts, stops or queues a file.
        CFNotificationCenterAddObserver(
            CFNotificationCenterGetDarwinNotifyCenter(), Unmanaged.passUnretained(self).toOpaque(),
            { _, _, _, _, _ in
                DispatchQueue.main.async {
                    ScreenRecorderBridge.shared.push()
                    Task { await ScreenRecorderBridge.shared.drain() }
                }
            },
            ScreenRecordingQueue.changedNotification as CFString, nil, .deliverImmediately)
    }

    func handle(_ body: [String: Any]) {
        switch body["op"] as? String ?? "status" {
        case "pick": showPicker()
        default: break
        }
        push()
    }

    // MARK: - Picker

    /// RPSystemBroadcastPickerView is the only public way to start a broadcast
    /// from an app, and it starts only from its own button. So the page's
    /// Record button taps that button. If a future iOS changes the picker's
    /// insides and there is no button to tap, the picker is shown on a sheet
    /// for the owner to tap directly.
    private func showPicker() {
        DispatchQueue.main.async {
            let picker = RPSystemBroadcastPickerView(frame: CGRect(x: 0, y: 0, width: 60, height: 60))
            picker.preferredExtension = ScreenRecordingQueue.extensionBundleID
            picker.showsMicrophoneButton = true
            if let button = picker.subviews.compactMap({ $0 as? UIButton }).first {
                // The view must be in a window for the system sheet to present.
                picker.alpha = 0.011
                picker.isUserInteractionEnabled = false
                self.webView?.addSubview(picker)
                button.sendActions(for: .touchUpInside)
                DispatchQueue.main.asyncAfter(deadline: .now() + 2) { picker.removeFromSuperview() }
                logger.info("ios_screen_recorder verdict=picker_tapped")
            } else {
                self.presentPickerSheet(picker)
                logger.warning("ios_screen_recorder verdict=picker_sheet reason=no_button")
            }
        }
    }

    private func presentPickerSheet(_ picker: RPSystemBroadcastPickerView) {
        guard let top = webView?.window?.rootViewController else { return }
        var presenter = top
        while let next = presenter.presentedViewController { presenter = next }
        let vc = UIViewController()
        vc.view.backgroundColor = .systemBackground
        let label = UILabel()
        label.text = "Tap to start screen recording"
        label.textAlignment = .center
        let stack = UIStackView(arrangedSubviews: [picker, label])
        stack.axis = .vertical
        stack.alignment = .center
        stack.spacing = 12
        stack.translatesAutoresizingMaskIntoConstraints = false
        vc.view.addSubview(stack)
        NSLayoutConstraint.activate([
            picker.widthAnchor.constraint(equalToConstant: 60),
            picker.heightAnchor.constraint(equalToConstant: 60),
            stack.centerXAnchor.constraint(equalTo: vc.view.centerXAnchor),
            stack.centerYAnchor.constraint(equalTo: vc.view.centerYAnchor),
        ])
        if let sheet = vc.sheetPresentationController { sheet.detents = [.medium()] }
        presenter.present(vc, animated: true)
    }

    // MARK: - Status

    func status() -> [String: Any] {
        var out: [String: Any] = ["available": true, "state": "idle", "pending_uploads": 0]
        guard let dir = ScreenRecordingQueue.sharedDirectory() else {
            out["last_error"] = "amux has no shared storage on this device (App Group missing)"
            return out
        }
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        out["state"] = ScreenRecordingQueue.isRecording(in: dir, nowMs: nowMs) ? "recording" : "idle"
        let pending = ScreenRecordingQueue.pending(in: dir)
        out["pending_uploads"] = pending.count
        let err = lastDrainError
            ?? pending.compactMap(\.lastError).last
            ?? AmuxStore.defaults.string(forKey: ScreenRecordingQueue.lastErrorKey)
        out["last_error"] = err ?? NSNull()
        return out
    }

    func push() {
        DispatchQueue.main.async {
            guard let wv = self.webView,
                  let data = try? JSONSerialization.data(withJSONObject: self.status()),
                  let json = String(data: data, encoding: .utf8) else { return }
            wv.evaluateJavaScript("window._iosScreenRecorderStatus && window._iosScreenRecorderStatus(\(json)); 0",
                                  completionHandler: nil)
        }
    }

    // MARK: - Queued uploads

    /// Upload recordings the extension could not, on launch and on every
    /// return to the foreground. One drain at a time per process; the server
    /// dedupes a file the extension is uploading at the same moment.
    @MainActor
    func drain() async {
        guard !draining, let dir = ScreenRecordingQueue.sharedDirectory() else { return }
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        ScreenRecordingQueue.recoverStale(in: dir, nowMs: nowMs)
        guard !ScreenRecordingQueue.pending(in: dir).isEmpty else { return }
        guard let server = AmuxStore.serverURL else {
            lastDrainError = "no amux server is selected; queued recordings upload once one is"
            push()
            return
        }
        draining = true
        defer { draining = false }
        let result = await ScreenRecordingQueue.drain(in: dir) { rec, file in
            try await ScreenRecordingUpload.upload(rec, file: file, server: server)
        }
        lastDrainError = result.lastError.map { "upload failed: \($0)" }
        if !result.uploaded.isEmpty {
            AmuxStore.defaults.removeObject(forKey: ScreenRecordingQueue.lastErrorKey)
        }
        if let err = result.lastError {
            await ScreenRecordingUpload.event("failed", server: server, reason: "upload: \(err)",
                                              extra: ["pending": result.failed.count])
        }
        logger.info("ios_screen_recorder verdict=drained uploaded=\(result.uploaded.count) failed=\(result.failed.count)")
        push()
    }
}
