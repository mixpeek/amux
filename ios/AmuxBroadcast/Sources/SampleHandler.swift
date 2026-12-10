import Foundation
import ReplayKit
import UIKit

/// amux's screen recorder on iOS: a ReplayKit Broadcast Upload Extension.
///
/// The owner starts it from the Record tab (the app shows the system broadcast
/// picker) or from Control Center. iOS shows its own prompt and its own red
/// recording indicator for the whole recording. Both are the system's and
/// nothing here hides or works around them.
///
/// What it captures: the whole screen, the device's app audio (the other side
/// of a call), and the microphone when the mic button in the system sheet is
/// on. An app can mark its content as protected, and iOS then blanks that
/// content in every recording (some call and streaming apps do). That is the
/// other app's choice and is not something to work around.
///
/// The recording is written to the App Group container, then uploaded to the
/// owner's amux server. If the upload fails or iOS ends this process first,
/// the file stays queued and the app uploads it the next time it opens.
final class SampleHandler: RPBroadcastSampleHandler {
    private var writer: ScreenWriter?
    private var dir: URL?
    private var active: ActiveRecording?
    private var startedAt = Date()
    private var lastBeat = Date.distantPast
    private var paused = false
    private let server = AmuxStore.serverURL

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        guard let dir = ScreenRecordingQueue.sharedDirectory() else {
            report("failed", reason: "amux has no shared storage on this device (the App Group is missing from the extension's profile)")
            finishBroadcastWithError(Self.error("amux could not open its shared storage. Reinstall amux, then try again."))
            return
        }
        self.dir = dir
        // A previous broadcast that iOS killed is queued before this one starts.
        ScreenRecordingQueue.recoverStale(in: dir, nowMs: Self.nowMs(), staleAfterMs: 0)

        startedAt = Date()
        let id = ScreenRecordingQueue.newID(now: startedAt)
        do {
            writer = try ScreenWriter(url: ScreenRecordingQueue.movieURL(id, in: dir))
        } catch {
            report("failed", reason: "the movie writer could not open: \(error.localizedDescription)")
            finishBroadcastWithError(Self.error("amux could not start the recording: \(error.localizedDescription)"))
            return
        }
        let a = ActiveRecording(id: id, startedAtMs: Self.ms(startedAt),
                                tzOffsetMin: ScreenRecordingQueue.tzOffsetMinutes(at: startedAt),
                                device: UIDevice.current.name, heartbeatMs: Self.ms(startedAt))
        active = a
        ScreenRecordingQueue.writeActive(a, in: dir)
        AmuxStore.defaults.removeObject(forKey: ScreenRecordingQueue.lastErrorKey)
        Self.notifyApp()
        report("started")
    }

    override func broadcastPaused() { paused = true }
    override func broadcastResumed() { paused = false }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with sampleBufferType: RPSampleBufferType) {
        guard !paused, let writer else { return }
        writer.append(sampleBuffer, type: sampleBufferType)
        if let why = writer.failure {
            self.writer = nil
            finishWithFailure(why)
            return
        }
        // Heartbeat: lets the app tell a live recording from one iOS killed.
        if sampleBufferType == .video, Date().timeIntervalSince(lastBeat) > 5, var a = active, let dir {
            lastBeat = Date()
            a.heartbeatMs = Self.nowMs()
            active = a
            ScreenRecordingQueue.writeActive(a, in: dir)
        }
    }

    override func broadcastFinished() {
        guard let writer, let dir, let a = active else { return }
        self.writer = nil
        let why = writer.finish()
        ScreenRecordingQueue.clearActive(in: dir)
        active = nil
        let durMs = max(0, Self.nowMs() - a.startedAtMs)
        let movie = ScreenRecordingQueue.movieURL(a.id, in: dir)
        let bytes = (try? FileManager.default.attributesOfItem(atPath: movie.path)[.size] as? NSNumber)?.intValue ?? 0
        report("stopped", extra: ["dur_ms": durMs, "bytes": bytes])

        if let why {
            // An unfinished movie is unplayable past its last fragment; keep it
            // only when something reached disk, and say why it ended.
            Self.recordError("the recording did not finish cleanly: \(why)")
            report("failed", reason: "writer: \(why)", extra: ["dur_ms": durMs, "bytes": bytes])
            if bytes == 0 {
                try? FileManager.default.removeItem(at: movie)
                Self.notifyApp()
                return
            }
        }
        let rec = PendingRecording(id: a.id, startedAtMs: a.startedAtMs, durMs: durMs,
                                   tzOffsetMin: a.tzOffsetMin, device: a.device, lastError: why)
        do {
            try ScreenRecordingQueue.enqueue(rec, in: dir)
        } catch {
            Self.recordError("could not queue the recording: \(error.localizedDescription)")
        }
        Self.notifyApp()
        uploadQueued(dir: dir, wait: 25)
        Self.notifyApp()
    }

    /// Upload what is queued, waiting at most `wait` seconds. iOS may end this
    /// process soon after `broadcastFinished` returns; anything not uploaded
    /// by then stays queued for the app.
    private func uploadQueued(dir: URL, wait: TimeInterval) {
        guard let server else {
            Self.recordError("no amux server is selected; the recording will upload once one is")
            return
        }
        let done = DispatchSemaphore(value: 0)
        Task.detached {
            let result = await ScreenRecordingQueue.drain(in: dir) { rec, file in
                try await ScreenRecordingUpload.upload(rec, file: file, server: server)
            }
            if let err = result.lastError {
                Self.recordError("upload failed: \(err)")
                await ScreenRecordingUpload.event("failed", server: server, reason: "upload: \(err)")
            }
            done.signal()
        }
        _ = done.wait(timeout: .now() + wait)
    }

    private func finishWithFailure(_ why: String) {
        Self.recordError(why)
        report("failed", reason: "writer: \(why)")
        finishBroadcastWithError(Self.error("amux stopped the recording: \(why)"))
    }

    /// Best effort and never blocks capture: an event that fails is dropped.
    private func report(_ event: String, reason: String? = nil, extra: [String: Any] = [:]) {
        guard let server else { return }
        Task.detached {
            await ScreenRecordingUpload.event(event, server: server, reason: reason, extra: extra)
        }
    }

    static func recordError(_ why: String) {
        AmuxStore.defaults.set(why, forKey: ScreenRecordingQueue.lastErrorKey)
    }

    static func notifyApp() {
        CFNotificationCenterPostNotification(CFNotificationCenterGetDarwinNotifyCenter(),
                                             CFNotificationName(ScreenRecordingQueue.changedNotification as CFString),
                                             nil, nil, true)
    }

    private static func error(_ text: String) -> NSError {
        NSError(domain: "io.amux.broadcast", code: 1, userInfo: [NSLocalizedDescriptionKey: text])
    }

    static func ms(_ d: Date) -> Int64 { Int64(d.timeIntervalSince1970 * 1000) }
    static func nowMs() -> Int64 { ms(Date()) }
}
