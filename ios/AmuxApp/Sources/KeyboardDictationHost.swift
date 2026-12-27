import AVFoundation
import Foundation
import os

/// The app half of keyboard dictation (KeyboardDictation.swift has the
/// contract and why it is split this way).
///
/// `amux://keyboard` starts a session: the audio engine runs with the mic so
/// iOS keeps amux alive in the background (UIBackgroundModes audio), and a
/// heartbeat in the App Group tells the keyboard the session is live. Between
/// the keyboard's `start` and `stop` the input is written to an .m4a; on stop
/// it goes to the server's /api/dictate and the text comes back through the
/// App Group. The session ends after `kbd.idleMinutes` (default 5) with no
/// take, when the person ends it, or when another recorder needs the mic.
@MainActor
final class KeyboardDictationHost: ObservableObject {
    static let shared = KeyboardDictationHost()

    @Published private(set) var phase: KeyboardDictation.Phase = .off
    @Published private(set) var lastError = ""

    private let log = Logger(subsystem: "io.amux", category: "keyboard-dictation")
    private let engine = AVAudioEngine()
    /// The take being written, shared with the audio thread under a lock:
    /// buffers are written in order, straight from the tap.
    /// While a take records it also measures each buffer's loudness and
    /// publishes the newest to the App Group about 15 times a second, for the
    /// keyboard's level meter; `peak` is the loudest level of the take.
    private final class Writer: @unchecked Sendable {
        private let lock = NSLock()
        private var file: AVAudioFile?
        private var lastPublish = 0.0
        private(set) var peak = 0.0
        /// Buffers measured this take: 0 means the peak is no reading at all.
        private(set) var measured = 0
        private let defaults = AmuxStore.defaults
        func set(_ f: AVAudioFile?) {
            lock.lock(); file = f; peak = 0; measured = 0; lastPublish = 0; lock.unlock()
            if f == nil { defaults.removeObject(forKey: KeyboardDictation.Key.level) }
        }
        func takePeak() -> (peak: Double, buffers: Int) { lock.lock(); defer { lock.unlock() }; return (peak, measured) }
        func write(_ b: AVAudioPCMBuffer) {
            lock.lock(); defer { lock.unlock() }
            guard let file else { return }
            try? file.write(from: b)
            guard let ch = b.floatChannelData, b.frameLength > 0 else { return }
            let level = KeyboardDictation.level(rms: KeyboardDictation.rms(UnsafeBufferPointer(start: ch[0], count: Int(b.frameLength))))
            peak = max(peak, level)
            measured += 1
            let now = Date().timeIntervalSince1970
            if now - lastPublish >= KeyboardDictation.levelInterval {
                lastPublish = now
                defaults.set([level, now], forKey: KeyboardDictation.Key.level)
            }
        }
    }
    private let writer = Writer()
    private var fileURL: URL?
    private var takeStarted: Date?
    private var take = ""
    private var heartbeat: Timer?
    private var idleUntil = Date.distantPast
    private var observing = false

    private var defaults: UserDefaults { AmuxStore.defaults }

    // MARK: Session

    func handle(url: URL) -> Bool {
        guard url.scheme?.lowercased() == "amux", url.host == "keyboard" else { return false }
        start()
        return true
    }

    func start() {
        observe()
        Task { await sendWaiting() }
        Task { await loadContextKinds() }
        if phase != .off { touch(); return }
        if Self.testClip != nil { begin(); return }
        guard PermissionKind.microphone.allowed() else {
            fail("The microphone is off for Amux. Turn it on in the app's Settings > Permissions, then tap the keyboard's mic again")
            return
        }
        // Asked for first: starting the engine without an answer gives an
        // input with no format, and tapping that ends the app.
        AVAudioSession.sharedInstance().requestRecordPermission { ok in
            Task { @MainActor in
                if ok { self.begin() }
                else { self.fail("Amux may not use the microphone. Allow it in iOS Settings > Apps > Amux, then tap the keyboard's mic again") }
            }
        }
    }

    private func begin() {
        guard phase == .off else { return }
        lastError = ""
        do {
            if try startTestClip() { goLive(); return }
            let s = AVAudioSession.sharedInstance()
            try s.setCategory(.playAndRecord, mode: .spokenAudio, options: [.mixWithOthers, .defaultToSpeaker, .allowBluetooth])
            try s.setActive(true)
            let input = engine.inputNode
            let format = input.outputFormat(forBus: 0)
            guard format.sampleRate > 0, format.channelCount > 0 else {
                fail("no microphone is available right now (a call may be using it)")
                return
            }
            input.removeTap(onBus: 0)
            let w = writer
            input.installTap(onBus: 0, bufferSize: 2048, format: format) { buf, _ in w.write(buf) }
            engine.prepare()
            try engine.start()
        } catch {
            fail("the microphone could not start: \(error.localizedDescription)")
            return
        }
        goLive()
    }

    private func goLive() {
        setPhase(.ready)
        touch()
        heartbeat?.invalidate()
        heartbeat = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.beat() }
        }
        beat()
        log.info("keyboard_dictation verdict=session_started idle_s=\(Int(KeyboardDictation.idleSeconds(self.defaults.object(forKey: KeyboardDictation.Key.idleMinutes) as? Int)))")
    }

    func end(_ why: String) {
        guard phase != .off else { return }
        stopTestClip()
        heartbeat?.invalidate(); heartbeat = nil
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        writer.set(nil)
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        defaults.set(0, forKey: KeyboardDictation.Key.heartbeat)
        setPhase(.off)
        log.info("keyboard_dictation verdict=session_ended why=\(why, privacy: .public)")
    }

    private func touch() {
        idleUntil = Date().addingTimeInterval(KeyboardDictation.idleSeconds(defaults.object(forKey: KeyboardDictation.Key.idleMinutes) as? Int))
        defaults.set(idleUntil.timeIntervalSince1970, forKey: KeyboardDictation.Key.sessionUntil)
    }

    private func beat() {
        if phase == .ready, Date() > idleUntil { end("idle"); return }
        defaults.set(Date().timeIntervalSince1970, forKey: KeyboardDictation.Key.heartbeat)
    }

    private func setPhase(_ p: KeyboardDictation.Phase) {
        phase = p
        defaults.set(p.rawValue, forKey: KeyboardDictation.Key.phase)
        KeyboardDictation.post(.state)
    }

    // MARK: Takes

    private func observe() {
        guard !observing else { return }
        observing = true
        // A call or Siri took the microphone. The engine is stopped, so the
        // heartbeat would promise a mic that hears nothing: end the session,
        // and the keyboard's next tap starts a new one.
        NotificationCenter.default.addObserver(forName: AVAudioSession.interruptionNotification, object: nil, queue: .main) { [weak self] n in
            guard (n.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt) == AVAudioSession.InterruptionType.began.rawValue else { return }
            Task { @MainActor in self?.interrupted() }
        }
        KeyboardDictation.observe(.start) { [weak self] in Task { @MainActor in self?.beginTake() } }
        KeyboardDictation.observe(.stop) { [weak self] in Task { @MainActor in await self?.finishTake() } }
        KeyboardDictation.observe(.cancel) { [weak self] in Task { @MainActor in self?.cancelTake() } }
    }

    private func interrupted() {
        guard phase == .ready || phase == .recording, Self.testClip == nil else { return }
        if phase == .recording {
            // What was said before the interruption is kept and sent like any
            // take that could not go at once, so it reaches Dictation history.
            writer.set(nil)
            let ms = Int((Date().timeIntervalSince(takeStarted ?? Date())) * 1000)
            let kept = fileURL.map { ms >= 800 && keep($0, take: take, ms: ms) } ?? false
            if !kept, let u = fileURL { try? FileManager.default.removeItem(at: u) }
            log.info("keyboard_dictation verdict=take_interrupted kept=\(kept) dur_ms=\(ms)")
            publish(KeyboardDictation.Result(take: take, error: kept ? "Something else took the microphone. What you said is saved to Dictation history"
                                                                     : "Something else took the microphone. Tap to start again"))
            if kept { Task { await sendWaiting() } }
        }
        end("interrupted")
    }

    private func beginTake() {
        if Self.testClip != nil, phase == .ready { beginTestTake(); return }
        guard phase == .ready else {
            if phase == .off { log.warning("keyboard_dictation verdict=start_without_session") }
            return
        }
        take = defaults.string(forKey: KeyboardDictation.Key.take) ?? UUID().uuidString
        // Recorded where it outlives the app: a take cut off by a crash is
        // found and sent by recoverInterrupted().
        try? FileManager.default.createDirectory(at: Self.recordingDir, withIntermediateDirectories: true)
        let url = Self.recordingDir.appendingPathComponent("kbd-\(take).m4a")
        let fmt = engine.inputNode.outputFormat(forBus: 0)
        do {
            let f = try AVAudioFile(forWriting: url, settings: [
                AVFormatIDKey: kAudioFormatMPEG4AAC,
                AVSampleRateKey: fmt.sampleRate,
                AVNumberOfChannelsKey: min(fmt.channelCount, 2),
                AVEncoderBitRateKey: 64_000,
            ], commonFormat: fmt.commonFormat, interleaved: fmt.isInterleaved)
            writer.set(f)
        } catch {
            fail("could not start a take: \(error.localizedDescription)")
            publish(KeyboardDictation.Result(take: take, error: "could not record"))
            return
        }
        fileURL = url
        takeStarted = Date()
        setPhase(.recording)
        touch()
    }

    private func cancelTake() {
        guard phase == .recording else { return }
        writer.set(nil)
        if let u = fileURL { try? FileManager.default.removeItem(at: u) }
        setPhase(.ready)
    }

    private func finishTake() async {
        guard phase == .recording, let url = fileURL else { return }
        let (peak, buffers) = writer.takePeak()
        writer.set(nil)  // releases the file, which finalizes it
        let ms = Int((Date().timeIntervalSince(takeStarted ?? Date())) * 1000)
        // A take that never rose above a quiet room says the mic heard nothing
        // (a muted route, a call holding the mic), before the server says so.
        // No buffer measured is a different fact from a quiet room: the tap
        // never delivered audio, or it was not float PCM.
        if buffers == 0 { log.warning("keyboard_dictation verdict=take_unmeasured measured=false buffers=0 dur_ms=\(ms)") }
        else if peak < 0.05 { log.warning("keyboard_dictation verdict=take_silent measured=true buffers=\(buffers) peak=\(peak, format: .fixed(precision: 3)) dur_ms=\(ms)") }
        else { log.info("keyboard_dictation verdict=take_level measured=true buffers=\(buffers) peak=\(peak, format: .fixed(precision: 3)) dur_ms=\(ms)") }
        let id = take
        setPhase(.transcribing)
        guard let server = AmuxStore.serverURL else {
            keep(url, take: id, ms: ms)
            publish(KeyboardDictation.Result(take: id, error: "No amux server is chosen in the app"))
            setPhase(.ready); return
        }
        // The keyboard's context for this take, if the settings allowed it. Logged by size only.
        let ctx = KeyboardDictation.contextHeader(defaults.object(forKey: KeyboardDictation.Key.context), take: id)
        defaults.removeObject(forKey: KeyboardDictation.Key.context)
        if let h = ctx.values.first { log.info("keyboard_dictation verdict=take_context_sent bytes=\(h.count)") }
        do {
            let d = try await AmuxClient.uploadFile(url, to: KeyboardDictation.dictateURL(server: server, take: id, ms: ms), contentType: "audio/mp4", server: server, headers: ctx)
            let text = d["text"] as? String ?? ""
            let error = d["error"] as? String ?? ""
            publish(KeyboardDictation.Result(take: id, text: text, error: !error.isEmpty ? error : text.isEmpty ? "Heard nothing. Tap to try again" : ""))
            log.info("keyboard_dictation verdict=take_transcribed dur_ms=\(ms) chars=\(text.count)")
            try? FileManager.default.removeItem(at: url)
        } catch {
            let status = Self.status(of: error)
            let kept = KeyboardDictation.worthKeeping(status: status) && keep(url, take: id, ms: ms)
            if !kept { try? FileManager.default.removeItem(at: url) }
            publish(KeyboardDictation.Result(take: id, error: kept ? "amux could not be reached. This take is saved and will be in Dictation history"
                                                                   : "Could not write it down: \(error.localizedDescription)"))
            log.error("keyboard_dictation verdict=take_failed kept=\(kept) status=\(status ?? 0) dur_ms=\(ms) error=\(error.localizedDescription, privacy: .public)")
        }
        setPhase(.ready)
        touch()
    }

    /// Which context kinds the keyboard may send (Dictation settings > Context
    /// for cleanup), written to the App Group for the keyboard. A server that
    /// cannot be read leaves them off.
    private func loadContextKinds() async {
        var kinds = ["surrounding": false, "selection": false]
        if let server = AmuxStore.serverURL, let s = try? await AmuxClient.getJSON(path: "api/dictation/settings", server: server) {
            kinds = KeyboardDictation.contextKinds(fromSettings: s)
        }
        defaults.set(kinds, forKey: KeyboardDictation.Key.contextKinds)
        log.info("keyboard_dictation verdict=context_kinds_loaded surrounding=\(kinds["surrounding"] == true) selection=\(kinds["selection"] == true)")
    }

    // MARK: Takes waiting for a connection

    private static var waitingDir: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("keyboard-takes", isDirectory: true)
    }
    private static var recordingDir: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("keyboard-recording", isDirectory: true)
    }
    /// A recording left by a take the app never finished (a crash or a kill
    /// mid-take) joins the takes waiting to send. Only files untouched for a
    /// minute, so a take being spoken now is left alone.
    private func recoverInterrupted() {
        let fm = FileManager.default
        let files = (try? fm.contentsOfDirectory(at: Self.recordingDir, includingPropertiesForKeys: [.contentModificationDateKey])) ?? []
        for f in files where f.pathExtension == "m4a" && f != fileURL {
            let at = (try? f.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
            guard at < Date().addingTimeInterval(-60) else { continue }
            let id = String(f.deletingPathExtension().lastPathComponent.dropFirst(4))
            let size = (try? f.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
            if size < 2000 { try? fm.removeItem(at: f); continue }
            let kept = keep(f, take: id.isEmpty ? UUID().uuidString : id, ms: 0)
            log.info("keyboard_dictation verdict=interrupted_take_recovered kept=\(kept) bytes=\(size)")
        }
    }
    private static func status(of error: Error) -> Int? {
        if case AmuxClient.ClientError.http(let code, _) = error { return code }
        return nil
    }

    @discardableResult
    private func keep(_ url: URL, take: String, ms: Int) -> Bool {
        do {
            try FileManager.default.createDirectory(at: Self.waitingDir, withIntermediateDirectories: true)
            try FileManager.default.moveItem(at: url, to: Self.waitingDir.appendingPathComponent(KeyboardDictation.waitingName(take: take, ms: ms)))
            return true
        } catch {
            log.error("keyboard_dictation verdict=take_not_kept error=\(error.localizedDescription, privacy: .public)")
            return false
        }
    }

    private var sendingWaiting = false
    /// Sends what waits, oldest first; stops at the first failure a later try
    /// can get past. Runs at a session start and when amux comes to the front.
    func sendWaiting() async {
        recoverInterrupted()
        guard !sendingWaiting, let server = AmuxStore.serverURL else { return }
        let files = ((try? FileManager.default.contentsOfDirectory(at: Self.waitingDir, includingPropertiesForKeys: [.creationDateKey])) ?? [])
            .sorted { ((try? $0.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast)
                    < ((try? $1.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast) }
        guard !files.isEmpty else { return }
        sendingWaiting = true
        defer { sendingWaiting = false }
        for f in files {
            guard let w = KeyboardDictation.parseWaiting(f.lastPathComponent) else { continue }
            do {
                _ = try await AmuxClient.uploadFile(f, to: KeyboardDictation.dictateURL(server: server, take: w.take, ms: w.ms), contentType: "audio/mp4", server: server)
                try? FileManager.default.removeItem(at: f)
                log.info("keyboard_dictation verdict=waiting_take_sent dur_ms=\(w.ms)")
            } catch {
                let status = Self.status(of: error)
                log.error("keyboard_dictation verdict=waiting_take_failed status=\(status ?? 0) waiting=\(files.count)")
                if KeyboardDictation.worthKeeping(status: status) { return }
                try? FileManager.default.removeItem(at: f)
            }
        }
    }

    // MARK: The simulator's clip
    //
    // A simulator's microphone is the Mac's. A test puts clip.m4a in
    // Documents/simtest and that is what is heard: the microphone is never
    // opened, and a silent sound keeps amux running behind the other app the
    // way the open microphone does on a phone. Debug simulator builds only.

    #if DEBUG && targetEnvironment(simulator)
    private static var testClip: URL? {
        let u = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0].appendingPathComponent("simtest/clip.m4a")
        return FileManager.default.fileExists(atPath: u.path) ? u : nil
    }
    private var silence: AVAudioPlayerNode?
    private let silentEngine = AVAudioEngine()
    private func startTestClip() throws -> Bool {
        guard Self.testClip != nil else { return false }
        try AVAudioSession.sharedInstance().setCategory(.playback, options: [.mixWithOthers])
        try AVAudioSession.sharedInstance().setActive(true)
        let n = AVAudioPlayerNode(), f = AVAudioFormat(standardFormatWithSampleRate: 44_100, channels: 1)!
        let b = AVAudioPCMBuffer(pcmFormat: f, frameCapacity: 44_100)!
        b.frameLength = 44_100
        silentEngine.attach(n)
        silentEngine.connect(n, to: silentEngine.mainMixerNode, format: f)
        try silentEngine.start()
        n.scheduleBuffer(b, at: nil, options: .loops)
        n.play()
        silence = n
        return true
    }
    private func stopTestClip() {
        guard let n = silence else { return }
        n.stop(); silentEngine.stop(); silentEngine.detach(n); silence = nil
    }
    private func beginTestTake() {
        guard let clip = Self.testClip else { return }
        take = defaults.string(forKey: KeyboardDictation.Key.take) ?? UUID().uuidString
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("kbd-\(take).m4a")
        try? FileManager.default.removeItem(at: url)
        guard (try? FileManager.default.copyItem(at: clip, to: url)) != nil else { return }
        fileURL = url
        takeStarted = Date()
        setPhase(.recording)
        touch()
    }
    #else
    private static var testClip: URL? { nil }
    private func startTestClip() throws -> Bool { false }
    private func stopTestClip() {}
    private func beginTestTake() {}
    #endif

    private func publish(_ r: KeyboardDictation.Result) {
        defaults.set(r.dictionary, forKey: KeyboardDictation.Key.result)
        KeyboardDictation.post(.done)
    }

    private func fail(_ why: String) {
        lastError = why
        log.error("keyboard_dictation verdict=session_failed why=\(why, privacy: .public)")
        end("failed")
    }
}
