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
    private final class Writer: @unchecked Sendable {
        private let lock = NSLock()
        private var file: AVAudioFile?
        func set(_ f: AVAudioFile?) { lock.lock(); file = f; lock.unlock() }
        func write(_ b: AVAudioPCMBuffer) { lock.lock(); defer { lock.unlock() }; try? file?.write(from: b) }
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
        if phase != .off { touch(); return }
        do {
            let s = AVAudioSession.sharedInstance()
            try s.setCategory(.playAndRecord, mode: .spokenAudio, options: [.mixWithOthers, .defaultToSpeaker, .allowBluetooth])
            try s.setActive(true)
            let input = engine.inputNode
            let format = input.outputFormat(forBus: 0)
            input.removeTap(onBus: 0)
            let w = writer
            input.installTap(onBus: 0, bufferSize: 4096, format: format) { buf, _ in w.write(buf) }
            engine.prepare()
            try engine.start()
        } catch {
            fail("the microphone could not start: \(error.localizedDescription)")
            return
        }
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
        KeyboardDictation.observe(.start) { [weak self] in Task { @MainActor in self?.beginTake() } }
        KeyboardDictation.observe(.stop) { [weak self] in Task { @MainActor in await self?.finishTake() } }
        KeyboardDictation.observe(.cancel) { [weak self] in Task { @MainActor in self?.cancelTake() } }
    }

    private func beginTake() {
        guard phase == .ready else {
            if phase == .off { log.warning("keyboard_dictation verdict=start_without_session") }
            return
        }
        take = defaults.string(forKey: KeyboardDictation.Key.take) ?? UUID().uuidString
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("kbd-\(take).m4a")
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
        writer.set(nil)  // releases the file, which finalizes it
        let ms = Int((Date().timeIntervalSince(takeStarted ?? Date())) * 1000)
        let id = take
        setPhase(.transcribing)
        defer { try? FileManager.default.removeItem(at: url) }
        guard let server = AmuxStore.serverURL else {
            publish(KeyboardDictation.Result(take: id, error: "no amux server selected in the app"))
            setPhase(.ready); return
        }
        var c = URLComponents(url: server.appendingPathComponent("api/dictate"), resolvingAgainstBaseURL: false)!
        c.queryItems = [.init(name: "mime", value: "audio/mp4"), .init(name: "dur_ms", value: String(ms)),
                        .init(name: "clip", value: String(id.filter { $0.isLetter || $0.isNumber || $0 == "-" }.prefix(64)))]
        do {
            let d = try await AmuxClient.uploadFile(url, to: c.url!, contentType: "audio/mp4", server: server)
            let text = d["text"] as? String ?? ""
            publish(KeyboardDictation.Result(take: id, text: text, error: text.isEmpty ? (d["error"] as? String ?? "") : ""))
            log.info("keyboard_dictation verdict=take_transcribed dur_ms=\(ms) chars=\(text.count)")
        } catch {
            publish(KeyboardDictation.Result(take: id, error: "transcription failed: \(error.localizedDescription)"))
            log.error("keyboard_dictation verdict=take_failed dur_ms=\(ms) error=\(error.localizedDescription, privacy: .public)")
        }
        setPhase(.ready)
        touch()
    }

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
