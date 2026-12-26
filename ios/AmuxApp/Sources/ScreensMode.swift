import SwiftUI
import UIKit
import WebKit
import os.log

private let logger = Logger(subsystem: "io.amux.app", category: "ScreensMode")

/// The Screens tab showing another computer (screens.js, `amuxScreens` bridge).
///
/// The page draws the picture; only the app can give it the whole phone. While a
/// computer is open: no status bar, no home indicator over the picture, both
/// landscape ways, a system swipe that needs a second try at the edges, and the
/// app's own two-finger tap and back swipe out of the way, because on a remote
/// computer those are a right click and a drag.
final class ScreensMode: ObservableObject {
    static let shared = ScreensMode()

    @Published private(set) var on = false
    private weak var webView: WKWebView?
    private let tick = UIImpactFeedbackGenerator(style: .light)

    /// What iOS may turn to. The rest of the app stays upright on an iPhone.
    static func orientations(on: Bool, phone: Bool) -> UIInterfaceOrientationMask {
        if !phone { return .all }
        return on ? .allButUpsideDown : [.portrait, .portraitUpsideDown]
    }

    func handle(_ body: [String: Any], from view: WKWebView?) {
        switch body["op"] as? String {
        case "enter": set(true, view)
        case "leave": set(false, view)
        case "haptic": if on { tick.impactOccurred() }
        default: break
        }
    }

    /// The page went away (a reload, a crash, another server) without saying so.
    func pageGone(_ view: WKWebView?) {
        if on, webView == nil || webView === view { set(false, view) }
    }

    private func set(_ want: Bool, _ view: WKWebView?) {
        guard want != on else { return }
        webView = want ? view : nil
        view?.allowsBackForwardNavigationGestures = !want
        on = want
        if want { tick.prepare() }
        UIApplication.shared.isIdleTimerDisabled = want
        logger.info("verdict=screens_mode on=\(want, privacy: .public)")
        for case let scene as UIWindowScene in UIApplication.shared.connectedScenes {
            scene.windows.forEach { $0.rootViewController?.setNeedsUpdateOfSupportedInterfaceOrientations() }
            // Leaving on its side would strand an upright page there.
            if !want, UIDevice.current.userInterfaceIdiom == .phone {
                scene.requestGeometryUpdate(.iOS(interfaceOrientations: .portrait)) { error in
                    logger.error("verdict=screens_mode_rotate_refused error=\(error.localizedDescription, privacy: .public)")
                }
            }
        }
    }
}

extension View {
    /// The whole display for the picture while a computer is open.
    func screensMode(_ on: Bool) -> some View {
        statusBarHidden(on)
            .persistentSystemOverlays(on ? .hidden : .automatic)
            .defersSystemGestures(on: on ? .all : [])
    }
}
