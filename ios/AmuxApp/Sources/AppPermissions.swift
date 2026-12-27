import AVFoundation
import CoreBluetooth
import CoreMotion
import Photos
import SwiftUI
import UserNotifications
import WebKit
import os

private let log = Logger(subsystem: "io.amux.app", category: "Permissions")

/// Every permission the app uses, in one place (owner, 2026-12-26: "make sure
/// all permissions are requested on install ... and theyre configurable
/// enable/disable in settings").
///
/// - The first launch explains them on one screen, then shows iOS's questions
///   one after another. Asking turns nothing on: Location history and the
///   Health sync keep their own switches.
/// - Settings > Permissions has a switch for each. Off takes effect at once and
///   stops what is using it (PermissionKind.offKey); On asks iOS, or opens iOS
///   Settings when iOS will not ask again.
///
/// Verdicts: permission_setup_shown, permission_answered, permission_set.
@MainActor
final class AppPermissions: ObservableObject {
    static let shared = AppPermissions()

    @Published private(set) var states: [PermissionKind: PermissionState] = [:]
    @Published private(set) var off = Set(PermissionKind.allCases.filter { !$0.allowed() })
    @Published var showSetup = false
    @Published private(set) var asking: PermissionKind?

    private let motion = CMMotionActivityManager()
    private var central: CBCentralManager?
    private var started = false

    var kinds: [PermissionKind] { PermissionKind.allCases.filter { states[$0] != .unavailable } }
    func isOn(_ k: PermissionKind) -> Bool { PermissionRules.isOn(states[k] ?? .unknown, allowed: !off.contains(k)) }

    /// At launch: read what iOS says, then offer the first-launch questions if any are left.
    func start() async {
        guard !started else { return }
        started = true
        NotificationCenter.default.addObserver(forName: UIApplication.didBecomeActiveNotification, object: nil, queue: .main) { _ in
            Task { @MainActor in await AppPermissions.shared.refresh() }
        }
        GeoBridge.shared.onChange = { Task { @MainActor in await AppPermissions.shared.refresh() } }
        await refresh()
        #if DEBUG && targetEnvironment(simulator)
        // The other simulator tests start at the dashboard; PermissionSetupUITests asks for this screen.
        guard ProcessInfo.processInfo.environment["AMUX_PERMISSION_SETUP"] == "1" else { return }
        #endif
        let left = PermissionRules.toAsk(states, asked: asked)
        guard !left.isEmpty else { return }
        log.info("verdict=permission_setup_shown ids=\(left.map(\.rawValue).joined(separator: ","), privacy: .public)")
        showSetup = true
    }

    private var asked: Set<String> {
        get { Set(UserDefaults.standard.stringArray(forKey: PermissionRules.askedKey) ?? []) }
        set { UserDefaults.standard.set(newValue.sorted(), forKey: PermissionRules.askedKey) }
    }

    /// Every question iOS has not asked yet, one at a time. Each is noted as it
    /// is shown, so leaving halfway carries on from the next one.
    func askAll() async {
        guard asking == nil else { return }
        for k in PermissionRules.toAsk(states, asked: asked) {
            asked.insert(k.rawValue)
            await ask(k)
        }
    }

    // MARK: - Reading

    func refresh() async {
        var s: [PermissionKind: PermissionState] = [:]
        switch GeoBridge.shared.access {
        case .on: s[.location] = .granted
        case .off: s[.location] = .denied
        case .ask: s[.location] = .notAsked
        }
        if !CMMotionActivityManager.isActivityAvailable() { s[.motion] = .unavailable } else {
            switch CMMotionActivityManager.authorizationStatus() {
            case .notDetermined: s[.motion] = .notAsked
            case .authorized: s[.motion] = .granted
            default: s[.motion] = .denied
            }
        }
        s[.microphone] = Self.capture(.audio)
        s[.camera] = Self.capture(.video)
        switch PHPhotoLibrary.authorizationStatus(for: .addOnly) {
        case .notDetermined: s[.photos] = .notAsked
        case .authorized, .limited: s[.photos] = .granted
        default: s[.photos] = .denied
        }
        #if targetEnvironment(simulator)
        s[.bluetooth] = .unavailable   // no radio, and no question to show
        #else
        switch CBManager.authorization {
        case .notDetermined: s[.bluetooth] = .notAsked
        case .allowedAlways: s[.bluetooth] = .granted
        default: s[.bluetooth] = .denied
        }
        #endif
        switch await UNUserNotificationCenter.current().notificationSettings().authorizationStatus {
        case .notDetermined: s[.notifications] = .notAsked
        case .denied: s[.notifications] = .denied
        default: s[.notifications] = .granted
        }
        // iOS never tells an app which Health data it was allowed, only whether it has asked.
        s[.health] = await HealthSync.shared.accessState()
        if s != states { states = s }
    }

    private static func capture(_ t: AVMediaType) -> PermissionState {
        switch AVCaptureDevice.authorizationStatus(for: t) {
        case .notDetermined: return .notAsked
        case .authorized: return .granted
        default: return .denied
        }
    }

    // MARK: - Asking

    private func ask(_ k: PermissionKind) async {
        asking = k
        switch k {
        case .location:
            await withCheckedContinuation { c in GeoBridge.shared.requestAccess { _ in c.resume() } }
        case .motion:
            // Asking for a moment of history is what shows the question.
            await withCheckedContinuation { c in
                motion.queryActivityStarting(from: Date(timeIntervalSinceNow: -60), to: Date(), to: .main) { _, _ in c.resume() }
            }
        case .microphone: _ = await AVCaptureDevice.requestAccess(for: .audio)
        case .camera: _ = await AVCaptureDevice.requestAccess(for: .video)
        case .photos: _ = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
        case .bluetooth:
            central = CBCentralManager(delegate: nil, queue: .main)   // making one asks
            for _ in 0..<400 where CBManager.authorization == .notDetermined { try? await Task.sleep(nanoseconds: 300_000_000) }
            central = nil
        case .notifications:
            _ = try? await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge])
        case .health: await HealthSync.shared.requestAccess()
        }
        await refresh()
        asking = nil
        log.info("verdict=permission_answered id=\(k.rawValue, privacy: .public) state=\(self.states[k]?.rawValue ?? "-", privacy: .public)")
    }

    // MARK: - The switches

    func set(_ k: PermissionKind, _ on: Bool) {
        log.info("verdict=permission_set id=\(k.rawValue, privacy: .public) on=\(on, privacy: .public) ios=\(self.states[k]?.rawValue ?? "-", privacy: .public)")
        mark(k, on: on)
        guard on else { stop(k); return }
        resume(k)
        switch PermissionRules.turnOn(states[k] ?? .unknown) {
        case .nothing: break
        case .ask: Task { await ask(k) }
        case .openSettings:
            if let u = URL(string: UIApplication.openSettingsURLString) { UIApplication.shared.open(u) }
        }
    }

    /// Turning on a feature turns its permission back on (Location history, Health sync).
    func mark(_ k: PermissionKind, on: Bool) {
        guard on == off.contains(k) else { return }
        UserDefaults.standard.set(!on, forKey: k.offKey)
        if on { off.remove(k) } else { off.insert(k) }
    }

    private func resume(_ k: PermissionKind) {
        switch k {
        case .location: GeoBridge.shared.accessChanged()
        case .motion: LocationRecorder.shared.motionSwitched()
        case .bluetooth: BluetoothBridge.shared.switched(on: true)
        default: break
        }
    }

    /// Off means off now: whatever is using it stops.
    private func stop(_ k: PermissionKind) {
        switch k {
        case .location:
            GeoBridge.shared.accessChanged()
            if LocationRecorder.shared.enabled { LocationRecorder.shared.setEnabled(false) }
        case .motion: LocationRecorder.shared.motionSwitched()
        case .microphone:
            if ["recording", "paused"].contains(NativeRecorder.shared.state) { RecorderBridge.shared.handle(["op": "stop"]) }
            if ConverseBridge.shared.isActive { ConverseBridge.shared.handle(["op": "stop"]) }
            KeyboardDictationHost.shared.end("microphone switched off")
            RecorderBridge.shared.webView?.setMicrophoneCaptureState(.none)
        case .camera: RecorderBridge.shared.webView?.setCameraCaptureState(.none)
        case .photos: break
        case .bluetooth: BluetoothBridge.shared.switched(on: false)
        case .notifications: UNUserNotificationCenter.current().removeAllPendingNotificationRequests()
        case .health: if HealthSync.shared.enabled { HealthSync.shared.setEnabled(false) }
        }
    }
}

/// One permission: what it is for, and its switch.
private struct PermissionRow: View {
    @ObservedObject private var permissions = AppPermissions.shared
    let kind: PermissionKind

    var body: some View {
        Toggle(isOn: Binding(get: { permissions.isOn(kind) }, set: { permissions.set(kind, $0) })) {
            VStack(alignment: .leading, spacing: 2) {
                Text(kind.name)
                Text(kind.why).font(.footnote).foregroundStyle(.secondary)
                if permissions.states[kind] == .denied {
                    Text("Off in iOS Settings. Turning it on opens them.").font(.footnote).foregroundStyle(.secondary)
                }
            }
        }
        .accessibilityIdentifier("permission-" + kind.rawValue)
    }
}

/// Settings > Permissions.
struct PermissionsSettingsSection: View {
    @ObservedObject private var permissions = AppPermissions.shared

    var body: some View {
        Section {
            ForEach(permissions.kinds) { PermissionRow(kind: $0) }
        } header: {
            Text("Permissions")
        } footer: {
            Text("What Amux may use on this device. Off stops it at once. iOS lists them under Settings > Apps > Amux too.")
        }
        .task { await permissions.refresh() }
    }
}

/// The first launch: what Amux will ask for and why, then iOS's own questions.
/// One button, which always goes on to the questions (App Review 5.1.1).
struct PermissionSetupView: View {
    @ObservedObject private var permissions = AppPermissions.shared
    @State private var done = false

    var body: some View {
        NavigationStack {
            List {
                Section {
                    ForEach(permissions.kinds) { k in
                        if done { PermissionRow(kind: k) } else {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(k.name)
                                Text(k.why).font(.footnote).foregroundStyle(.secondary)
                            }
                        }
                    }
                } header: {
                    Text(done ? "Change any of these now, or later in Settings."
                         : "iOS will ask about each of these, one at a time. You can change your answers later in Settings.")
                        .textCase(nil)
                }
            }
            .navigationTitle("Set up Amux")
            .safeAreaInset(edge: .bottom) {
                Button {
                    if done { permissions.showSetup = false; return }
                    Task { await permissions.askAll(); done = true }
                } label: {
                    Text(done ? "Done" : "Continue").fontWeight(.semibold).foregroundStyle(Color.black).frame(maxWidth: .infinity, minHeight: 34)
                }
                .buttonStyle(.borderedProminent)
                .disabled(permissions.asking != nil)
                .accessibilityIdentifier("permission-setup-button")
                .padding()
                .background(.bar)
            }
        }
        .interactiveDismissDisabled()
    }
}
