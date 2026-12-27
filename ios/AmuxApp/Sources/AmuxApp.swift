import SwiftUI

@main
struct AmuxApp: App {
    @UIApplicationDelegateAdaptor(AmuxAppDelegate.self) private var appDelegate
    @StateObject private var serverManager = ServerManager()
    /// The status bar follows the page's color (PageAppearance.swift).
    @ObservedObject private var pageAppearance = PageAppearance.shared
    /// The Screens tab has another computer open (ScreensMode.swift).
    @ObservedObject private var screensMode = ScreensMode.shared
    /// The first launch asks for every permission (AppPermissions.swift).
    @ObservedObject private var permissions = AppPermissions.shared
    @Environment(\.scenePhase) private var scenePhase

    init() {
        CrashReports.shared.start()
        setUpGeoBridge()
        LocationRecorder.shared.resumeIfEnabled()
        HealthSync.shared.resumeIfEnabled()
    }

    var body: some Scene {
        WindowGroup {
            Group {
                if serverManager.hasServer {
                    ContentView()
                        .environmentObject(serverManager)
                } else {
                    ServerPickerView()
                        .environmentObject(serverManager)
                }
            }
            .preferredColorScheme(pageAppearance.scheme)
            .screensMode(screensMode.on)
            .task { await permissions.start() }
            .fullScreenCover(isPresented: $permissions.showSetup) { PermissionSetupView() }
            // A copied file link (https://<server>/f/<path>, or amux://) opens
            // that file here (DeepLink.swift). onOpenURL receives both the app's
            // scheme and universal links; the activity handler is the same path
            // for a universal link delivered as a browsing activity.
            // amux://keyboard: the amux keyboard asks for a dictation session
            // (KeyboardDictationHost); anything else is a deep link.
            .onOpenURL { url in
                if KeyboardDictationHost.shared.handle(url: url) { return }
                serverManager.open(deepLink: url)
            }
            .overlay(alignment: .top) { KeyboardSessionBanner() }
            .onContinueUserActivity(NSUserActivityTypeBrowsingWeb) { activity in
                if let url = activity.webpageURL { serverManager.open(deepLink: url) }
            }
        }
        // Shares queued while offline (ShareOutbox) go out when the app opens
        // or comes back to the foreground, as well as on the next share.
        .onChange(of: scenePhase) { phase in
            guard phase == .active else { return }
            Task { await ShareOutbox.drainShared() }
            // Keyboard takes that could not reach the server.
            Task { await KeyboardDictationHost.shared.sendWaiting() }
            // Screen recordings the broadcast extension could not upload.
            Task { await ScreenRecorderBridge.shared.drain() }
            // A server picked from the Home Screen icon before the app was running.
            serverManager.takeQuickAction()
        }
    }
}

/// The dashboard's location requests, answered under the app's own permission (GeoBridge.swift).
private func setUpGeoBridge() {
    let g = GeoBridge.shared
    g.switchedOn = { PermissionKind.location.allowed() }
    g.offMessage = "Location is off for Amux. Turn it on in the app's Settings > Permissions"
    g.isOwnPage = { from in
        let saved = AmuxStore.defaults.data(forKey: AmuxStore.savedServersKey)
            .flatMap { try? JSONDecoder().decode([SavedServer].self, from: $0) } ?? []
        guard let key = ServerPanes.key(of: from) else { return false }
        return (saved.compactMap { URL(string: $0.url) } + [AmuxStore.serverURL].compactMap { $0 }).contains { ServerPanes.key(of: $0) == key }
    }
}
