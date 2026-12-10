import Foundation

/// Screen recordings waiting to reach the owner's amux server (owner,
/// 2026-12-10: "I need a way to screen record in amux ... This should work on
/// mobile too iOS").
///
/// Compiled into the broadcast extension, the app and the unit tests. The
/// extension writes a recording into the App Group container; the app and the
/// extension both upload from there. Pure file bookkeeping, no ReplayKit, so
/// the tests drive it against a temp directory.
///
/// Layout of `<App Group>/ScreenRecordings/`:
///   - `<id>.mp4`     the movie. Present while recording and until a 2xx.
///   - `<id>.json`    a `PendingRecording`. Written only after the movie is
///                    finished, so a drain never uploads a half-written file.
///   - `active.json`  an `ActiveRecording` while the extension is capturing,
///                    with a heartbeat. A stale one means the extension was
///                    killed mid-recording; `recoverStale` queues what it wrote.
struct PendingRecording: Codable, Equatable {
    var id: String
    /// Epoch milliseconds when capture began.
    var startedAtMs: Int64
    var durMs: Int64
    /// Minutes east of UTC at `startedAtMs`.
    var tzOffsetMin: Int
    var device: String
    var attempts: Int = 0
    var lastError: String?

    var fileName: String { id + ".mp4" }
}

struct ActiveRecording: Codable, Equatable {
    var id: String
    var startedAtMs: Int64
    var tzOffsetMin: Int
    var device: String
    var heartbeatMs: Int64
}

enum ScreenRecordingQueue {
    /// Bundle id of the broadcast extension; the app's picker names it so the
    /// system sheet preselects amux.
    static let extensionBundleID = "com.EthanSteininger.nextup.Broadcast"
    /// Darwin notification the extension posts when it starts, stops or queues
    /// a recording, so the app can push fresh status to the page.
    static let changedNotification = "io.amux.screenrec.changed"
    /// App Group defaults key holding the last error either process hit.
    static let lastErrorKey = "screenRecLastError"
    static let activeName = "active.json"

    /// The queue directory inside the App Group container, created on demand.
    /// nil when the App Group entitlement is missing (a provisioning mistake).
    static func sharedDirectory(appGroup: String = "group.com.EthanSteininger.nextup") -> URL? {
        guard let root = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroup) else {
            return nil
        }
        return directory(root: root)
    }

    static func directory(root: URL) -> URL {
        let dir = root.appendingPathComponent("ScreenRecordings", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    // MARK: - Ids and the upload URL

    /// The server accepts 6 to 64 characters of [A-Za-z0-9_-].
    static func isValidID(_ id: String) -> Bool {
        guard (6...64).contains(id.count) else { return false }
        return id.unicodeScalars.allSatisfy { c in
            (c >= "a" && c <= "z") || (c >= "A" && c <= "Z") || (c >= "0" && c <= "9") || c == "_" || c == "-"
        }
    }

    /// `ios-20261210-143005-a1b2c3`: sortable by start, unique per device.
    static func newID(now: Date = Date(), random: String = UUID().uuidString) -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.timeZone = TimeZone(identifier: "UTC")
        f.dateFormat = "yyyyMMdd-HHmmss"
        let tail = random.lowercased().filter { $0.isHexDigit }.prefix(6)
        return "ios-\(f.string(from: now))-\(tail)"
    }

    static func tzOffsetMinutes(at date: Date, zone: TimeZone = .current) -> Int {
        zone.secondsFromGMT(for: date) / 60
    }

    /// `POST <server>/api/recordings/upload?id=...&started_at=...&dur_ms=...
    /// &tz_offset_min=...&mime=video/mp4&device=...&source=ios`.
    ///
    /// `+` is escaped by hand: URLComponents leaves it literal in a query, and
    /// a form decoder reads a literal `+` as a space ("iPhone 16+" would
    /// arrive as "iPhone 16 ").
    static func uploadURL(server: URL, recording r: PendingRecording) -> URL? {
        guard var comps = URLComponents(url: server.appendingPathComponent("api/recordings/upload"),
                                        resolvingAgainstBaseURL: false) else { return nil }
        comps.queryItems = [
            URLQueryItem(name: "id", value: r.id),
            URLQueryItem(name: "started_at", value: String(r.startedAtMs)),
            URLQueryItem(name: "dur_ms", value: String(r.durMs)),
            URLQueryItem(name: "tz_offset_min", value: String(r.tzOffsetMin)),
            URLQueryItem(name: "mime", value: "video/mp4"),
            URLQueryItem(name: "device", value: r.device),
            URLQueryItem(name: "source", value: "ios"),
        ]
        comps.percentEncodedQuery = comps.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
        return comps.url
    }

    // MARK: - Pending queue

    private static func jsonURL(_ id: String, in dir: URL) -> URL { dir.appendingPathComponent(id + ".json") }
    static func movieURL(_ id: String, in dir: URL) -> URL { dir.appendingPathComponent(id + ".mp4") }

    private static let encoder: JSONEncoder = {
        let e = JSONEncoder()
        e.keyEncodingStrategy = .convertToSnakeCase
        return e
    }()
    private static let decoder: JSONDecoder = {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }()

    /// Queue a finished recording. Atomic write, so the other process never
    /// reads half a record.
    static func enqueue(_ r: PendingRecording, in dir: URL) throws {
        try encoder.encode(r).write(to: jsonURL(r.id, in: dir), options: .atomic)
    }

    /// Queued recordings, oldest first. A record whose movie is gone is
    /// dropped: there is nothing left to upload.
    static func pending(in dir: URL) -> [PendingRecording] {
        let names = (try? FileManager.default.contentsOfDirectory(atPath: dir.path)) ?? []
        var out: [PendingRecording] = []
        for name in names where name.hasSuffix(".json") && name != activeName {
            let url = dir.appendingPathComponent(name)
            guard let data = try? Data(contentsOf: url),
                  let r = try? decoder.decode(PendingRecording.self, from: data) else { continue }
            if !FileManager.default.fileExists(atPath: movieURL(r.id, in: dir).path) {
                try? FileManager.default.removeItem(at: url)
                continue
            }
            out.append(r)
        }
        return out.sorted { ($0.startedAtMs, $0.id) < ($1.startedAtMs, $1.id) }
    }

    /// The server answered 2xx: the movie and its record go.
    static func complete(id: String, in dir: URL) {
        try? FileManager.default.removeItem(at: movieURL(id, in: dir))
        try? FileManager.default.removeItem(at: jsonURL(id, in: dir))
    }

    /// Count the attempt and keep the error. A no-op when the record is gone,
    /// which happens when the other process finished the upload first.
    static func markFailed(id: String, error: String, in dir: URL) {
        let url = jsonURL(id, in: dir)
        guard let data = try? Data(contentsOf: url),
              var r = try? decoder.decode(PendingRecording.self, from: data) else { return }
        r.attempts += 1
        r.lastError = error
        try? enqueue(r, in: dir)
    }

    // MARK: - The recording in progress

    static func writeActive(_ a: ActiveRecording, in dir: URL) {
        try? encoder.encode(a).write(to: dir.appendingPathComponent(activeName), options: .atomic)
    }

    static func readActive(in dir: URL) -> ActiveRecording? {
        guard let data = try? Data(contentsOf: dir.appendingPathComponent(activeName)) else { return nil }
        return try? decoder.decode(ActiveRecording.self, from: data)
    }

    static func clearActive(in dir: URL) {
        try? FileManager.default.removeItem(at: dir.appendingPathComponent(activeName))
    }

    /// The extension refreshes the heartbeat every few seconds while capturing.
    static func isRecording(in dir: URL, nowMs: Int64, freshWithinMs: Int64 = 15_000) -> Bool {
        guard let a = readActive(in: dir) else { return false }
        return nowMs - a.heartbeatMs <= freshWithinMs
    }

    /// An `active.json` whose heartbeat stopped means iOS killed the extension
    /// before `broadcastFinished` (memory limit, crash). The movie is written
    /// in fragments, so what reached disk is still worth uploading: queue it,
    /// with the reason, instead of leaving it orphaned. Returns what it queued.
    @discardableResult
    static func recoverStale(in dir: URL, nowMs: Int64, staleAfterMs: Int64 = 60_000) -> PendingRecording? {
        guard let a = readActive(in: dir), nowMs - a.heartbeatMs > staleAfterMs else { return nil }
        clearActive(in: dir)
        let movie = movieURL(a.id, in: dir)
        let size = (try? FileManager.default.attributesOfItem(atPath: movie.path)[.size] as? NSNumber)?.intValue ?? 0
        guard size > 0 else {
            try? FileManager.default.removeItem(at: movie)
            return nil
        }
        let r = PendingRecording(
            id: a.id, startedAtMs: a.startedAtMs, durMs: max(0, a.heartbeatMs - a.startedAtMs),
            tzOffsetMin: a.tzOffsetMin, device: a.device, attempts: 0,
            lastError: "the broadcast stopped without finishing; uploading what was written")
        try? enqueue(r, in: dir)
        return r
    }

    // MARK: - Drain

    struct DrainResult: Equatable {
        var uploaded: [String] = []
        var failed: [String] = []
        var lastError: String?
    }

    /// Upload every queued recording. `upload` throws on anything but a 2xx;
    /// the server dedupes a repeat of the same id and bytes, so a retry after a
    /// lost response is safe. The file is deleted only after a 2xx.
    static func drain(in dir: URL,
                      upload: (PendingRecording, URL) async throws -> Void) async -> DrainResult {
        var result = DrainResult()
        for r in pending(in: dir) {
            do {
                try await upload(r, movieURL(r.id, in: dir))
                complete(id: r.id, in: dir)
                result.uploaded.append(r.id)
            } catch {
                let msg = error.localizedDescription
                markFailed(id: r.id, error: msg, in: dir)
                result.failed.append(r.id)
                result.lastError = msg
            }
        }
        return result
    }
}
