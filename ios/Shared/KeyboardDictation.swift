import Foundation

/// Dictation from the amux keyboard, in any app (owner, 2026-12-15: "add iOS
/// keyboard dictation with the amux iOS app").
///
/// iOS never gives a keyboard extension the microphone, even with Full Access.
/// So the amux app records and the keyboard drives it, the way Wispr Flow's
/// keyboard does:
///
/// 1. The first mic tap with no live session opens amux (`amux://keyboard`).
///    amux starts a keyboard session: it holds the audio session in the
///    background (UIBackgroundModes audio) and writes a heartbeat to the App
///    Group every second. The person swipes back to the app they were in.
/// 2. While the heartbeat is fresh, a mic tap posts `start`, the next tap
///    `stop`. amux records between them, sends the take to the server's
///    `/api/dictate`, writes the text to the App Group and posts `done`.
/// 3. The keyboard reads the result for its own take id and types it in.
///
/// The two sides talk through Darwin notifications (no payload, any process)
/// and the shared App Group defaults (the payload). This file is the contract
/// both targets compile; the logic in it is unit tested (KeyboardDictationTests).
enum KeyboardDictation {
    static let openURL = URL(string: "amux://keyboard")!

    enum Signal: String, CaseIterable {
        case start = "io.amux.keyboard.start"
        case stop = "io.amux.keyboard.stop"
        case cancel = "io.amux.keyboard.cancel"
        case done = "io.amux.keyboard.done"
        case state = "io.amux.keyboard.state"
    }

    /// App Group keys.
    enum Key {
        static let heartbeat = "kbd.heartbeat"        // Double, seconds since 1970
        static let sessionUntil = "kbd.sessionUntil"  // Double: when the idle session ends
        static let take = "kbd.take"                  // String: the take id the keyboard asked for
        static let phase = "kbd.phase"                // String: KeyboardDictation.Phase
        static let result = "kbd.result"              // [String: Any]: Result.dictionary
        static let idleMinutes = "kbd.idleMinutes"    // Int: session length after the last take
        static let level = "kbd.level"                // [Double]: [loudness 0...1, seconds since 1970]
        static let contextKinds = "kbd.contextKinds"  // [String: Bool]: which context kinds the owner allows
        static let context = "kbd.context"            // [String: String]: the field around the cursor, for one take
    }

    // MARK: Context for cleanup
    //
    // The server can fit a take's words to the text already in the field
    // (api/dictation_clean.rs, research item 1). A keyboard may read the text
    // before and after the cursor and the selection (documentContextBeforeInput,
    // documentContextAfterInput, selectedText), nothing else of the app. It
    // does so only when Dictation settings > Context for cleanup allows that
    // kind: amux reads the settings at each session start and writes the
    // switches here; the keyboard writes the context for the take it starts.

    /// The kinds the keyboard may send, from the server's `context_kinds`.
    static func contextKinds(fromSettings settings: [String: Any]) -> [String: Bool] {
        let k = (settings["settings"] as? [String: Any])?["context_kinds"] as? [String: Any] ?? [:]
        return ["surrounding": k["surrounding"] as? Bool ?? false, "selection": k["selection"] as? Bool ?? false]
    }

    /// The context the keyboard keeps for a take: only allowed kinds, each cut
    /// to the server's share (6000 characters before, 3000 after and selected).
    static func takeContext(take: String, before: String?, after: String?, selection: String?, kinds: [String: Bool]) -> [String: String]? {
        var c: [String: String] = [:]
        if kinds["surrounding"] == true {
            if let b = before, !b.isEmpty { c["before"] = String(b.suffix(6000)) }
            if let a = after, !a.isEmpty { c["after"] = String(a.prefix(3000)) }
        }
        if kinds["selection"] == true, let s = selection, !s.isEmpty { c["selection"] = String(s.prefix(3000)) }
        guard !c.isEmpty else { return nil }
        c["take"] = take
        return c
    }

    /// The `X-Amux-Dictation-Context` header for a take's stored context, or
    /// nil when it holds none or belongs to another take.
    static func contextHeader(_ stored: Any?, take: String) -> [String: String] {
        guard let d = stored as? [String: String], d["take"] == take else { return [:] }
        var body = d
        body.removeValue(forKey: "take")
        guard !body.isEmpty, let json = try? JSONSerialization.data(withJSONObject: body) else { return [:] }
        return ["X-Amux-Dictation-Context": json.base64EncodedString()]
    }

    /// The host's state, as the keyboard shows it.
    enum Phase: String {
        case off, ready, recording, transcribing
    }

    /// A session counts as live while its heartbeat is this fresh.
    static let heartbeatFresh: TimeInterval = 3
    static let defaultIdleMinutes = 5

    static func isLive(heartbeat: Double?, now: Date = Date()) -> Bool {
        guard let h = heartbeat, h > 0 else { return false }
        let age = now.timeIntervalSince1970 - h
        return age >= -1 && age <= heartbeatFresh
    }

    /// How long a session stays up after its last take, from the setting,
    /// held to 1...60 minutes.
    static func idleSeconds(_ setting: Int?) -> TimeInterval {
        let m = setting ?? defaultIdleMinutes
        return TimeInterval(min(max(m, 1), 60) * 60)
    }

    /// One take's outcome. The keyboard types `text` only when `take` is the
    /// one it asked for, so a late result from an earlier take is never typed
    /// into the wrong field.
    struct Result: Equatable {
        var take: String
        var text: String
        var error: String

        var dictionary: [String: Any] { ["take": take, "text": text, "error": error] }

        init(take: String, text: String = "", error: String = "") {
            self.take = take; self.text = text; self.error = error
        }

        init?(_ d: Any?) {
            guard let d = d as? [String: Any], let take = d["take"] as? String, !take.isEmpty else { return nil }
            self.init(take: take, text: d["text"] as? String ?? "", error: d["error"] as? String ?? "")
        }

        /// What to type for this take, or nil if the result is not for it or
        /// carries no words. A leading space joins it to the word before the
        /// cursor the way a person would type it.
        func insertion(for asked: String, before: String?) -> String? {
            guard take == asked, error.isEmpty else { return nil }
            let words = text.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !words.isEmpty else { return nil }
            if let b = before, let last = b.last, !last.isWhitespace, !"([{\"'".contains(last) {
                return " " + words
            }
            return words
        }
    }

    // MARK: Sound level while recording
    //
    // The keyboard shows the take's loudness the way iOS dictation does
    // (owner, 2026-12-20: "when I talk and there's sound, there should be an
    // indication of the sound"). amux measures each audio buffer and writes the
    // newest level to the App Group about 15 times a second; the keyboard
    // draws it and treats a level older than `levelFresh` as silence.

    static let levelInterval: TimeInterval = 1.0 / 15
    static let levelFresh: TimeInterval = 0.5

    /// Root mean square of one buffer's samples.
    static func rms(_ samples: UnsafeBufferPointer<Float>) -> Float {
        guard !samples.isEmpty else { return 0 }
        var sum: Float = 0
        for x in samples { sum += x * x }
        return (sum / Float(samples.count)).squareRoot()
    }

    /// Loudness on a 0...1 scale: -55 dBFS (a quiet room) reads 0, -10 dBFS
    /// (speech close to the phone) reads 1.
    static func level(rms: Float) -> Double {
        let db = 20 * log10(Double(max(rms, 1e-7)))
        return min(max((db + 55) / 45, 0), 1)
    }

    /// The stored level if it is fresh, else nil.
    static func freshLevel(_ stored: Any?, now: Date = Date()) -> Double? {
        guard let v = stored as? [Double], v.count == 2 else { return nil }
        let age = now.timeIntervalSince1970 - v[1]
        guard age >= -1, age <= levelFresh else { return nil }
        return min(max(v[0], 0), 1)
    }

    // MARK: Takes that could not be sent
    //
    // A take whose upload failed used to be deleted, so the words were gone:
    // not typed, and not in Dictation history either. Its audio now waits in a
    // folder and goes out when amux next runs with a connection. The take's id
    // is the clip id, so a take the server did store is answered, not stored
    // twice. The text is not typed late; it is in Dictation history.

    /// A waiting take's file: its id and length are in the name.
    static func waitingName(take: String, ms: Int) -> String {
        "\(take.filter { $0.isLetter || $0.isNumber || $0 == "-" }.prefix(64))_\(max(0, ms)).m4a"
    }
    static func parseWaiting(_ name: String) -> (take: String, ms: Int)? {
        guard name.hasSuffix(".m4a") else { return nil }
        let p = name.dropLast(4).split(separator: "_")
        guard p.count == 2, !p[0].isEmpty, let ms = Int(p[1]) else { return nil }
        return (String(p[0]), ms)
    }
    static func dictateURL(server: URL, take: String, ms: Int) -> URL {
        var c = URLComponents(url: server.appendingPathComponent("api/dictate"), resolvingAgainstBaseURL: false)!
        c.queryItems = [.init(name: "mime", value: "audio/mp4"), .init(name: "dur_ms", value: String(ms)),
                        .init(name: "source", value: "ios_keyboard"),
                        .init(name: "clip", value: String(take.filter { $0.isLetter || $0.isNumber || $0 == "-" }.prefix(64)))]
        return c.url!
    }
    /// Whether sending the same audio again can help: not when the server read
    /// it and refused it (422 audio_unreadable, 413 too large, 400).
    static func worthKeeping(status: Int?) -> Bool { !([400, 413, 422] as [Int?]).contains(status) }

    // MARK: Darwin notifications

    static func post(_ s: Signal) {
        CFNotificationCenterPostNotification(CFNotificationCenterGetDarwinNotifyCenter(),
                                             CFNotificationName(s.rawValue as CFString), nil, nil, true)
    }

    /// Observe a signal. Darwin callbacks are C functions with no captures, so
    /// handlers live in a table keyed by name and run on the main queue.
    static func observe(_ s: Signal, _ handler: @escaping () -> Void) {
        handlers[s.rawValue, default: []].append(handler)
        guard handlers[s.rawValue]?.count == 1 else { return }
        CFNotificationCenterAddObserver(CFNotificationCenterGetDarwinNotifyCenter(), nil, { _, _, name, _, _ in
            guard let n = name?.rawValue as String? else { return }
            DispatchQueue.main.async { KeyboardDictation.handlers[n]?.forEach { $0() } }
        }, s.rawValue as CFString, nil, .deliverImmediately)
    }

    static var handlers: [String: [() -> Void]] = [:]
}
