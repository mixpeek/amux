import Foundation
import HealthKit
import UIKit
import os

private let log = Logger(subsystem: "io.amux.app", category: "Health")

/// Reads Apple Health and uploads it to the owner's own amux server
/// (AMUX-8650, docs/design/health-data.md). Off until the owner turns it on.
///
/// - Read-only. One anchored query per type: the first sync reads everything,
///   or a year of the types written all day, each later one only what changed
///   (new samples and deletions). The anchor advances only after what it
///   returned is in the durable buffer, so a crash re-reads rather than skips.
/// - Observer queries with background delivery wake the app when Health
///   changes; foreground and "Sync now" sync too.
/// - Every sample goes to a durable buffer first; uploads drain it, 1000 per
///   request, and a sample leaves only once the server accepted it.
/// - Each decision logs under `io.amux.app` / `Health` and shows in `status`.
@MainActor
final class HealthSync: ObservableObject {
    static let shared = HealthSync()

    static let enabledKey = "healthSyncEnabled"
    static let lastUploadKey = "healthSyncLastUpload"
    static let lastReadKey = "healthSyncLastRead"
    static let readCountKey = "healthSyncReadCount"

    @Published private(set) var enabled = UserDefaults.standard.bool(forKey: HealthSync.enabledKey)
    @Published private(set) var available = HKHealthStore.isHealthDataAvailable()
    @Published private(set) var pending = 0
    @Published private(set) var lastUpload: Double = UserDefaults.standard.double(forKey: HealthSync.lastUploadKey)
    @Published private(set) var lastRead: Double = UserDefaults.standard.double(forKey: HealthSync.lastReadKey)
    /// Lifetime count of samples read from Health and buffered.
    @Published private(set) var readCount = UserDefaults.standard.integer(forKey: HealthSync.readCountKey)
    @Published private(set) var uploadedCount = 0
    @Published private(set) var lastError: String?
    @Published private(set) var syncing = false

    let store = HKHealthStore()
    let samples: DurableBuffer<HealthUpload>
    let deletions: DurableBuffer<HealthDeletion>
    private let anchorDir: URL
    private var observers: [HKObserverQuery] = []
    private var uploadFailures = 0
    private var askedAgain = false
    private var lastAttempt: Double = 0

    private init() {
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("health", isDirectory: true)
        samples = DurableBuffer(url: dir.appendingPathComponent("samples.jsonl"))
        deletions = DurableBuffer(url: dir.appendingPathComponent("deleted.jsonl"))
        anchorDir = dir.appendingPathComponent("anchors", isDirectory: true)
        try? FileManager.default.createDirectory(at: anchorDir, withIntermediateDirectories: true)
        pending = samples.count + deletions.count
        NotificationCenter.default.addObserver(forName: UIApplication.didBecomeActiveNotification,
                                               object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor in if self?.enabled == true { await self?.sync(why: "foreground") } }
        }
    }

    /// Called at every launch, including a background launch for a Health change.
    func resumeIfEnabled() {
        if enabled { start() }
    }

    func setEnabled(_ on: Bool) {
        if on { AppPermissions.shared.mark(.health, on: true) }
        enabled = on
        UserDefaults.standard.set(on, forKey: Self.enabledKey)
        if on { start() } else { stop() }
    }

    static let answeredKey = "healthAccessAnswered"

    /// Whether the owner has answered iOS's Health sheet. iOS never says what was
    /// allowed, and right after an Allow it can still say it should ask
    /// (simulator, 2026-12-27), so an answer is remembered here.
    func accessState() async -> PermissionState {
        guard available else { return .unavailable }
        guard let s = try? await store.statusForAuthorizationRequest(toShare: Self.shareTypes, read: HealthCatalog.readTypes) else { return .unknown }
        let answered = UserDefaults.standard.bool(forKey: Self.answeredKey)
        log.info("health access: ios=\(s.rawValue, privacy: .public) answered=\(answered, privacy: .public)")
        if answered || s == .unnecessary { return .granted }
        return s == .shouldRequest ? .notAsked : .unknown
    }

    /// Asks for access and reads nothing: the sync has its own switch.
    func requestAccess() async {
        do {
            try await store.requestAuthorization(toShare: Self.shareTypes, read: HealthCatalog.readTypes)
            UserDefaults.standard.set(true, forKey: Self.answeredKey)
        } catch { log.error("health authorization failed: \(error.localizedDescription, privacy: .public)") }
    }

    private func start() {
        guard available else {
            lastError = "Health data is not available on this device"
            return
        }
        Task {
            do {
                try await store.requestAuthorization(toShare: Self.shareTypes, read: HealthCatalog.readTypes)
                UserDefaults.standard.set(true, forKey: Self.answeredKey)
            } catch {
                lastError = "Health access: \(error.localizedDescription)"
                log.error("health authorization failed: \(error.localizedDescription, privacy: .public)")
                return
            }
            startObservers()
            await sync(why: "start")
        }
    }

    private func stop() {
        for q in observers { store.stop(q) }
        observers = []
        for t in HealthCatalog.sampleTypes {
            store.disableBackgroundDelivery(for: t) { _, _ in }
        }
        log.info("health sync off")
    }

    /// Write access is asked only in a Debug simulator build, where the e2e test
    /// seeds samples (SimTestHarness); the shipped app only reads.
    static var shareTypes: Set<HKSampleType> {
        #if DEBUG && targetEnvironment(simulator)
        return [HKQuantityType(.stepCount), HKQuantityType(.heartRate), HKQuantityType(.bloodGlucose), HKQuantityType(.bodyMass),
                HKCategoryType(.sleepAnalysis), HKCategoryType(.headache)]
        #else
        return []
        #endif
    }

    private func startObservers() {
        guard observers.isEmpty else { return }
        for t in HealthCatalog.sampleTypes {
            let q = HKObserverQuery(sampleType: t, predicate: nil) { [weak self] _, done, error in
                Task { @MainActor in
                    if error == nil { await self?.sync(why: "observer") }
                    done()
                }
            }
            store.execute(q)
            observers.append(q)
            store.enableBackgroundDelivery(for: t, frequency: .hourly) { ok, error in
                if !ok { log.error("background delivery refused for \(t.identifier, privacy: .public): \(error?.localizedDescription ?? "", privacy: .public)") }
            }
        }
    }

    // MARK: - Read

    private func anchorURL(_ t: HKSampleType) -> URL { anchorDir.appendingPathComponent(t.identifier + ".anchor") }

    private func loadAnchor(_ t: HKSampleType) -> HKQueryAnchor? {
        guard let d = try? Data(contentsOf: anchorURL(t)) else { return nil }
        return try? NSKeyedUnarchiver.unarchivedObject(ofClass: HKQueryAnchor.self, from: d)
    }

    private nonisolated static func saveAnchor(_ a: HKQueryAnchor, to url: URL) {
        if let d = try? NSKeyedArchiver.archivedData(withRootObject: a, requiringSecureCoding: true) {
            try? d.write(to: url, options: .atomic)
        }
    }

    /// New samples and deletions of one type since its anchor, into the buffers,
    /// a page at a time.
    ///
    /// The first sync used to ask HealthKit for a type's whole history in one
    /// query and convert it on the main thread. A type with years of samples
    /// (heart rate, steps) ran the app out of memory or past iOS's watchdog, and
    /// every relaunch started the same read again (owner, 2026-12-19: "amux ios
    /// keeps crashing", from the first launch after Health sync was turned on).
    /// Now each page is at most `HealthRules.readPage` samples, converted and
    /// written on HealthKit's own queue, its anchor saved before the next page,
    /// and the buffer is uploaded when it grows past `HealthRules.pendingCap`
    /// (reading stops there while the server cannot take more).
    private func read(_ t: HKSampleType) async -> Int {
        var total = 0, pages = 0
        while true {
            if samples.count + deletions.count >= HealthRules.pendingCap {
                await upload()
                if samples.count + deletions.count >= HealthRules.pendingCap {
                    log.info("health read paused: type=\(t.identifier, privacy: .public) waiting=\(self.samples.count + self.deletions.count, privacy: .public) verdict=health_read_paused_buffer_full")
                    return total
                }
            }
            let page = await readPage(t)
            total += page.stored
            pages += 1
            if !page.more { break }
            await Task.yield()
        }
        if pages > 1 { log.info("health read type=\(t.identifier, privacy: .public) pages=\(pages, privacy: .public) samples=\(total, privacy: .public)") }
        return total
    }

    private func readPage(_ t: HKSampleType) async -> (stored: Int, more: Bool) {
        let anchor = loadAnchor(t)
        // Applied on every page, so the year's limit holds past the first page.
        let predicate = HealthRules.firstSyncStart(t.identifier).map { HKQuery.predicateForSamples(withStart: $0, end: nil) }
        let samples = self.samples, deletions = self.deletions, anchorURL = self.anchorURL(t)
        let limit = HealthRules.readPage
        return await withCheckedContinuation { (cont: CheckedContinuation<(stored: Int, more: Bool), Never>) in
            let q = HKAnchoredObjectQuery(type: t, predicate: predicate, anchor: anchor, limit: limit) {
                _, added, deleted, newAnchor, error in
                // HealthKit's queue, never the main thread.
                if let error {
                    // Not authorized or locked: HealthKit says so here, per type.
                    log.debug("health read \(t.identifier, privacy: .public) failed: \(error.localizedDescription, privacy: .public)")
                    cont.resume(returning: (0, false))
                    return
                }
                let ups = (added ?? []).compactMap(HealthConvert.upload)
                let dels = (deleted ?? []).map { HealthDeletion(id: $0.uuid.uuidString) }
                let ok = samples.append(ups) && deletions.append(dels)
                if ok, let newAnchor { HealthSync.saveAnchor(newAnchor, to: anchorURL) }
                if !ok { log.error("health buffer write failed: type=\(t.identifier, privacy: .public) verdict=health_buffer_write_failed") }
                cont.resume(returning: (ok ? ups.count + dels.count : 0, ok && (added?.count ?? 0) >= limit))
            }
            store.execute(q)
        }
    }

    /// Read every type, then upload what waits.
    func sync(why: String) async {
        guard enabled else { return }
        // Asked again while a pass runs: a type already read in it may have
        // changed since, so one more pass follows instead of dropping the ask.
        if syncing { askedAgain = true; return }
        syncing = true
        defer {
            syncing = false
            pending = samples.count + deletions.count
            if askedAgain { askedAgain = false; Task { await sync(why: "asked during a sync") } }
        }
        var got = 0
        for t in HealthCatalog.sampleTypes { got += await read(t) }
        if got > 0 {
            readCount += got
            UserDefaults.standard.set(readCount, forKey: Self.readCountKey)
        }
        lastRead = Date().timeIntervalSince1970
        UserDefaults.standard.set(lastRead, forKey: Self.lastReadKey)
        log.info("health read (\(why, privacy: .public)): new=\(got, privacy: .public) waiting=\(self.samples.count + self.deletions.count, privacy: .public)")
        await upload()
    }

    // MARK: - Upload

    private var device: String {
        "iphone-" + (UIDevice.current.identifierForVendor?.uuidString.prefix(8).lowercased() ?? "unknown")
    }

    func upload() async {
        let now = Date().timeIntervalSince1970
        guard let server = AmuxStore.serverURL, now - lastAttempt >= HealthRules.backoff(failures: uploadFailures) else { return }
        lastAttempt = now
        var sent = 0
        do {
            while true {
                let batch = samples.first(HealthRules.batchSize)
                let dels = deletions.first(HealthRules.batchSize)
                if batch.isEmpty && dels.isEmpty { break }
                let body: [String: Any] = [
                    "device": device,
                    "samples": try batch.map { try JSONSerialization.jsonObject(with: JSONEncoder().encode($0)) },
                    "deleted": dels.map(\.id),
                ]
                let reply = try await AmuxClient.postJSON(path: "api/healthkit/samples", body: body, server: server)
                guard reply["ok"] as? Bool == true else {
                    throw AmuxClient.ClientError.malformed("health upload not acknowledged")
                }
                samples.remove(ids: Set(batch.map(\.id)))
                deletions.remove(ids: Set(dels.map(\.id)))
                sent += batch.count + dels.count
                if batch.count < HealthRules.batchSize && dels.count < HealthRules.batchSize { break }
            }
            if sent > 0 {
                lastUpload = Date().timeIntervalSince1970
                UserDefaults.standard.set(lastUpload, forKey: Self.lastUploadKey)
                uploadedCount += sent
                log.info("health upload ok: sent=\(sent, privacy: .public)")
            }
            uploadFailures = 0
            lastError = nil
        } catch {
            uploadFailures += 1
            lastError = error.localizedDescription
            log.error("health upload failed: failures=\(self.uploadFailures, privacy: .public) error=\(error.localizedDescription, privacy: .public)")
        }
        pending = samples.count + deletions.count
    }

    /// For Settings and the simulator e2e test.
    var status: [String: Any] {
        ["enabled": enabled, "available": available, "pending": pending, "read": readCount,
         "uploaded": uploadedCount, "last_upload": lastUpload, "last_read": lastRead,
         "error": lastError ?? NSNull(), "syncing": syncing]
    }
}
