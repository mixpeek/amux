import SwiftUI
import WebKit
import Security
import os.log

private let logger = Logger(subsystem: "io.amux.app", category: "WebView")

struct WebView: UIViewRepresentable {
    let url: URL
    /// This server's page is the one on screen (ServerPanes.swift). Only that web view owns
    /// the recorder and notification bridges, which talk to one page at a time.
    var isActive: Bool = true
    @Binding var isLoading: Bool
    @Binding var canGoBack: Bool
    @Binding var canGoForward: Bool
    @Binding var loadError: String?
    /// True while the page shown is not the dashboard (DashboardPage), so
    /// ContentView can offer the way back.
    @Binding var offDashboard: Bool
    /// Non-nil while the page on screen cannot reach the server: either the
    /// saved copy loaded offline, or a live page that lost its connection
    /// (OfflineCopy.swift). ContentView shows the offline badge from it.
    @Binding var offline: OfflineCopy.Badge?
    /// Hands ContentView the web view, for its back button.
    var onWebView: (WKWebView) -> Void = { _ in }
    let onNavigationAction: (WKNavigationAction) -> WKNavigationActionPolicy
    var onSettingsGesture: () -> Void = {}
    /// The dashboard asked the app for something (`amuxApp` bridge, app.js `_appBridge`):
    /// "switch-server" or "settings".
    var onAppBridge: (String) -> Void = { _ in }

    func makeCoordinator() -> Coordinator {
        Coordinator(self)
    }

    func makeUIView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.allowsInlineMediaPlayback = true
        config.dataDetectorTypes = []

        let webView = AmuxWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = context.coordinator
        webView.uiDelegate = context.coordinator
        webView.allowsBackForwardNavigationGestures = true
        // "AmuxApp/<build>": every page request and beacon then says which app
        // build sent it. A native bug report could not tell an old TestFlight
        // build from current code (2026-12-22). Readers match the "AmuxApp"
        // substring, and location.rs already parses "AmuxApp/<n>".
        let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "0"
        webView.customUserAgent = (webView.value(forKey: "userAgent") as? String ?? "") + " AmuxApp/" + build
        // .never, NOT .automatic. The dashboard ships `viewport-fit=cover` and
        // 39 `env(safe-area-inset-*)` rules, so it already carves the notch and
        // the home indicator itself. `.automatic` makes UIKit inset the scroll
        // view by the SAME safe area, and the two stack: measured on an
        // iPhone 17 simulator, a dead band above the worker header and another
        // below the composer, both far larger than the 59pt/34pt insets that
        // explain them.
        //
        // The page is the right owner of that decision, because it is the only
        // side that knows which of its elements are pinned to an edge.
        webView.scrollView.contentInsetAdjustmentBehavior = .never
        webView.isOpaque = false
        webView.backgroundColor = UIColor(red: 0.165, green: 0.176, blue: 0.196, alpha: 1) // #2A2D32, amux dark bg
        // The status bar's text color follows the page (PageAppearance.swift).
        // Only the page on screen decides it: a second server's pane in the
        // background must not flip the status bar under the one shown.
        context.coordinator.themeObservation = webView.observe(\.themeColor, options: [.initial, .new]) { [weak coordinator = context.coordinator] view, _ in
            let color = view.themeColor
            DispatchQueue.main.async {
                guard coordinator?.parent.isActive ?? false else { return }
                PageAppearance.shared.follow(color)
            }
        }

        // A TWO-FINGER TAP opens Settings. It was a one-finger long press, which
        // is also how iOS starts a text selection, so selecting any text opened
        // the Settings sheet over it (owner, 2026-12-12: "whenever i highlight
        // text in ios this pops up"). A one-finger press now belongs to the
        // page. The dashboard's Switch server button, the error screen and the
        // offline strip still open Settings too. It must never take a touch
        // from the page: cancelsTouchesInView and delaysTouchesBegan stay
        // false, and it recognizes alongside WebKit's own recognizers.
        let twoFinger = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleTwoFingerTap(_:)))
        twoFinger.numberOfTouchesRequired = 2
        twoFinger.cancelsTouchesInView = false
        twoFinger.delaysTouchesBegan = false
        twoFinger.delaysTouchesEnded = false
        twoFinger.delegate = context.coordinator
        webView.addGestureRecognizer(twoFinger)

        // Pull-to-refresh, only where a reload helps (Coordinator.applyPull).
        let refresh = UIRefreshControl()
        refresh.addTarget(context.coordinator, action: #selector(Coordinator.handleRefresh(_:)), for: .valueChanged)
        context.coordinator.refreshControl = refresh
        context.coordinator.applyPull(webView, wanted: offline != nil || loadError != nil || offDashboard)
        context.coordinator.webView = webView
        DispatchQueue.main.async { onWebView(webView) }
        #if DEBUG && targetEnvironment(simulator)
        SimTestHarness.shared.attach(webView)   // simulator tests only (SimTestHarness.swift)
        #endif

        // Capture JS console.log/error/warn into os_log
        let script = WKUserScript(source: """
            (function() {
                const _log = console.log, _warn = console.warn, _err = console.error;
                function post(level, args) {
                    window.webkit.messageHandlers.consoleLog.postMessage(
                        { level: level, message: Array.from(args).map(String).join(' ') }
                    );
                }
                console.log = function() { post('log', arguments); _log.apply(console, arguments); };
                console.warn = function() { post('warn', arguments); _warn.apply(console, arguments); };
                console.error = function() { post('error', arguments); _err.apply(console, arguments); };
                window.addEventListener('error', function(e) {
                    post('error', ['Uncaught: ' + e.message + ' at ' + e.filename + ':' + e.lineno]);
                });
                window.addEventListener('unhandledrejection', function(e) {
                    post('error', ['Unhandled rejection: ' + (e.reason || e)]);
                });
            })();
            """, injectionTime: .atDocumentStart, forMainFrameOnly: false)
        config.userContentController.add(context.coordinator, name: "consoleLog")
        // Map > Location history talks to the native recorder through this
        // bridge (AMUX-5458): status, enable, disable, upload.
        config.userContentController.add(context.coordinator, name: "amuxLocation")
        // navigator.geolocation (GeoBridge.swift, shared with the Mac app).
        GeoBridge.shared.install(config)
        // The Record tab drives the native recorder, which keeps recording
        // while the app is hidden (RecorderBridge.swift).
        config.userContentController.add(context.coordinator, name: "amuxRecorder")
        // The Record tab's screen recording starts the AmuxBroadcast extension
        // through the system picker (ScreenRecorderBridge.swift).
        config.userContentController.add(context.coordinator, name: "amuxScreenRecorder")
        // The Converse tab's voice conversation, which keeps going with the
        // screen locked (ConverseBridge.swift).
        config.userContentController.add(context.coordinator, name: "amuxConverse")
        // Messages notifications (NotifyBridge.swift).
        config.userContentController.add(context.coordinator, name: "amuxNotify")
        // Messages reminders, scheduled as local notifications so they fire with
        // the app suspended (NotifyBridge.remind).
        config.userContentController.add(context.coordinator, name: "amuxRemind")
        // The Bluetooth tab's sensors, streamed natively (BluetoothBridge.swift).
        config.userContentController.add(context.coordinator, name: "amuxBluetooth")
        // Teleprompter selfie takes go to Photos through this bridge (AA-39).
        config.userContentController.addScriptMessageHandler(MediaBridge(), contentWorld: .page, name: "amuxMedia")
        // The dashboard's Switch server and amux Cloud account buttons (app.js _appBridge).
        // The page called this bridge for weeks before the app registered it, so in the app
        // both buttons were hidden or did nothing.
        config.userContentController.add(context.coordinator, name: "amuxApp")
        // The Screens tab: the whole phone for another computer (ScreensMode.swift).
        config.userContentController.add(context.coordinator, name: "amuxScreens")
        // Whether the selection is plain page text or inside something the
        // owner edits (AmuxWebView below).
        config.userContentController.add(context.coordinator, name: "amuxEditMenu")
        config.userContentController.addUserScript(WKUserScript(source: AmuxWebView.selectionScript,
                                                                injectionTime: .atDocumentStart, forMainFrameOnly: true))
        config.userContentController.addUserScript(script)

        context.coordinator.requestedURL = url
        if isActive { context.coordinator.takeBridges(webView) }
        context.coordinator.loadFromServer(webView, url)
        logger.info("Loading URL: \(url.absoluteString)")
        return webView
    }

    func updateUIView(_ webView: WKWebView, context: Context) {
        // Reload only when the REQUESTED server changed.
        //
        // This used to compare the WEBVIEW'S CURRENT url against the target,
        // and that is an infinite loop whenever the server cannot be reached.
        // WebKit parks an unreachable navigation on `about:blank`, whose host
        // and port never match, so this reloaded; the reload flips isLoading,
        // SwiftUI re-renders, updateUIView runs again, and it reloads again.
        // Measured against an unreachable host: "Navigation started" ->
        // "Navigation finished: about:blank" repeating every ~3ms, 3327 commits
        // in 18 seconds.
        //
        // It is also why no error could ever appear. Each spurious didFinish
        // set loadError = nil and isLoading = false, so the overlay was cleared
        // thousands of times a second and the user saw an unexplained dark
        // screen while the phone burned battery.
        //
        // Comparing against what we ASKED for is stable: about:blank is not a
        // server switch, so it no longer triggers one.
        // The coordinator reads the server from `parent`, so it must see this
        // view's values: a switched server kept `parent.url` on the old one,
        // and an unreachable new server fell back to the old server's page
        // (land-gate review, 2026-11-12).
        let previous = context.coordinator.parent.url
        let wasActive = context.coordinator.parent.isActive
        context.coordinator.parent = self
        context.coordinator.applyPull(webView, wanted: offline != nil || loadError != nil || offDashboard)
        if isActive && !wasActive {
            context.coordinator.takeBridges(webView)
            // The pane brought forward says the status bar's color now.
            PageAppearance.shared.follow(webView.themeColor)
        }
        if context.coordinator.requestedURL != url {
            context.coordinator.requestedURL = url
            if DashboardPage.root(of: previous) != DashboardPage.root(of: url) {
                context.coordinator.serverChanged()
            }
            context.coordinator.loadFromServer(webView, url)
        }
    }

    /// A server's pane closed (ServerPanes.limit, a removed server): stop its page, so its
    /// live connection to the server ends with it.
    static func dismantleUIView(_ webView: WKWebView, coordinator: Coordinator) {
        webView.stopLoading()
        ScreensMode.shared.pageGone(webView)
        webView.configuration.userContentController.removeAllScriptMessageHandlers()
        coordinator.disarmWatchdog()
        coordinator.stopReconnectProbe()
        logger.info("ios_server_pane verdict=closed host=\(coordinator.parent.url.host ?? "-", privacy: .public)")
    }

    // MARK: - Coordinator
    class Coordinator: NSObject, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler, UIGestureRecognizerDelegate {
        var parent: WebView
        weak var webView: WKWebView?
        /// Watches the page's theme-color (PageAppearance.swift).
        var themeObservation: NSKeyValueObservation?
        var refreshControl: UIRefreshControl?
        /// The URL we last ASKED the web view to load. Compared against the
        /// desired URL in updateUIView; see the note there for why the web
        /// view's own `url` is the wrong thing to compare.
        var requestedURL: URL?

        // MARK: - Offline (OfflineCopy.swift)

        /// A dashboard page is committed in the web view. A failed reload or
        /// pull-to-refresh leaves it on screen, so it is kept and marked
        /// offline instead of being covered by the error screen.
        var showingDashboard = false
        /// The current attempt is the load from WebKit's cache. Reset by every
        /// load that goes to the server, so each one gets one fallback.
        var triedSavedCopy = false
        private var savedCopyNavigation: WKNavigation?
        private var reconnectTimer: Timer?
        private lazy var probeSession = URLSession(configuration: .ephemeral,
                                                   delegate: SelfHostedTrust(), delegateQueue: nil)

        init(_ parent: WebView) {
            self.parent = parent
            super.init()
            NotificationCenter.default.addObserver(forName: LocationRecorder.statusChanged,
                                                   object: nil, queue: .main) { [weak self] _ in
                Task { @MainActor in self?.pushLocationStatus() }
            }
            // Back in the foreground while offline: look for the server now
            // rather than at the next tick of the reconnect timer.
            NotificationCenter.default.addObserver(forName: UIApplication.didBecomeActiveNotification,
                                                   object: nil, queue: .main) { [weak self] _ in
                guard let self, self.parent.offline != nil else { return }
                self.probeServer(reason: "foreground")
            }
        }

        deinit {
            reconnectTimer?.invalidate()
            watchdog?.cancel()
        }

        /// Another server: the page on screen and its offline state belong to
        /// the old one, so neither may stand in for the new one.
        func serverChanged() {
            showingDashboard = false
            stopReconnectProbe()
            DispatchQueue.main.async { [weak self] in self?.parent.offline = nil }
        }

        /// Every load that should reach the server goes through here.
        func loadFromServer(_ webView: WKWebView, _ url: URL) {
            triedSavedCopy = false
            savedCopyNavigation = nil
            webView.load(URLRequest(url: url))
            armWatchdog(host: url.host)
        }

        /// A navigation failed, or never answered (`error` nil: the watchdog).
        /// Returns true when the offline path handled it, false when the
        /// error screen should show.
        func handleFailure(_ webView: WKWebView, navigation: WKNavigation?, error: NSError?) -> Bool {
            let server = parent.url
            let defaults = AmuxStore.defaults
            let unreachable = error.map(OfflineCopy.isUnreachable) ?? true
            let wasSavedCopy = triedSavedCopy
            let savedAt = OfflineCopy.savedAt(server: server, defaults: defaults)
            let decision = OfflineCopy.decide(unreachable: unreachable, showingDashboard: showingDashboard,
                                              savedAt: savedAt, triedSavedCopy: triedSavedCopy)
            let why = error.map { "\($0.domain)/\($0.code)" } ?? "watchdog"
            let host = server.host ?? "-"
            switch decision {
            case .keepPage:
                webView.stopLoading()
                if parent.offline == nil {
                    parent.offline = OfflineCopy.Badge(savedAt: nil, since: Date())
                }
                logger.info("offline_load verdict=kept_page host=\(host, privacy: .public) error=\(why, privacy: .public)")
                startReconnectProbe()
                return true
            case .loadSavedCopy:
                triedSavedCopy = true
                let url = OfflineCopy.cachedURL(for: requestedURL ?? server, server: server)
                var req = URLRequest(url: url)
                req.cachePolicy = .returnCacheDataElseLoad
                savedCopyNavigation = webView.load(req)
                armWatchdog(host: url.host)
                logger.info("offline_load verdict=loading_saved_copy host=\(host, privacy: .public) error=\(why, privacy: .public) saved_at=\(savedAt?.description ?? "-", privacy: .public)")
                return true
            case .showError:
                if wasSavedCopy && savedAt != nil && unreachable {
                    // The record said a copy existed and WebKit had none (its
                    // cache was cleared), so stop promising one.
                    OfflineCopy.forget(server: server, defaults: defaults)
                    logger.error("offline_load verdict=saved_copy_missing host=\(host, privacy: .public)")
                } else if unreachable {
                    logger.error("offline_load verdict=no_saved_copy host=\(host, privacy: .public) error=\(why, privacy: .public)")
                }
                return false
            }
        }

        /// The error-screen text for an unreachable server with nothing saved.
        func noCopySuffix(_ error: NSError?) -> String {
            let unreachable = error.map(OfflineCopy.isUnreachable) ?? true
            return unreachable ? "\n\n" + OfflineCopy.noCopyMessage : ""
        }

        private func startReconnectProbe() {
            guard reconnectTimer == nil else { return }
            let t = Timer(timeInterval: 5, repeats: true) { [weak self] _ in
                self?.probeServer(reason: "timer")
            }
            RunLoop.main.add(t, forMode: .common)
            reconnectTimer = t
        }

        func stopReconnectProbe() {
            reconnectTimer?.invalidate()
            reconnectTimer = nil
        }

        /// Ask the server whether it answers. Any HTTP reply counts: the
        /// dashboard's own reads say whether it is healthy.
        func probeServer(reason: String) {
            var req = URLRequest(url: DashboardPage.root(of: parent.url).appendingPathComponent("health"),
                                 cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 4)
            req.httpMethod = "GET"
            probeSession.dataTask(with: req) { [weak self] _, response, _ in
                guard response is HTTPURLResponse else { return }
                DispatchQueue.main.async { self?.reconnected(reason: reason) }
            }.resume()
        }

        /// The server answers again. The dashboard catches up by itself (its
        /// polling, and the `online` handler that drains the outbox); the
        /// event is dispatched because a stopped server or a dead Tailscale
        /// route never fire it, while airplane mode does.
        private func reconnected(reason: String) {
            guard let badge = parent.offline else { return }
            stopReconnectProbe()
            parent.offline = nil
            let offlineS = Int(Date().timeIntervalSince(badge.since))
            let fromCopy = badge.savedAt != nil
            logger.info("offline_load verdict=reconnected via=\(reason, privacy: .public) offline_s=\(offlineS) saved_copy=\(fromCopy)")
            let beacon: [String: Any] = ["kind": "ios-offline", "verdict": "reconnected", "via": reason,
                                         "offline_s": offlineS, "saved_copy": fromCopy,
                                         "measured": true, "n_considered": 1]
            let json = (try? JSONSerialization.data(withJSONObject: beacon))
                .flatMap { String(data: $0, encoding: .utf8) } ?? "{}"
            let js = "(function(){try{window.dispatchEvent(new Event('online'));}catch(e){}"
                + "try{fetch((typeof API!=='undefined'?API:'')+'/api/client-debug',{method:'POST',"
                + "headers:{'Content-Type':'application/json'},keepalive:true,body:JSON.stringify(\(json))})"
                + ".catch(function(){});}catch(e){}})()"
            webView?.evaluateJavaScript(js)
        }

        /// Hand the recorder's status to the dashboard's Location history tab.
        @MainActor
        func pushLocationStatus() {
            guard let webView,
                  let data = try? JSONSerialization.data(withJSONObject: LocationRecorder.shared.status),
                  let json = String(data: data, encoding: .utf8) else { return }
            webView.evaluateJavaScript("window.__amuxNativeLocation && window.__amuxNativeLocation(\(json))")
        }

        // MARK: - Load watchdog
        //
        // THE ERROR OVERLAY ONLY EXISTS FOR NAVIGATIONS THAT FAIL, and a
        // navigation can do neither. `loadError` is set exclusively by
        // `didFail` and `didFailProvisionalNavigation`, so a load that starts
        // and never resolves leaves `loadError` nil and the view blank.
        // ContentView then renders the WebView and nothing else, which is a
        // dark empty screen with no message and no retry.
        //
        // That is the reported symptom, and the owner's screenshot pins WHICH
        // variant it was: a thin linear bar under the status bar, which is
        // ContentView's `if isLoading { ProgressView(.linear) }`. isLoading
        // true with loadError nil means the navigation had started and never
        // finished or failed. Reproduced here against an unreachable host: two
        // minutes, no overlay, no progress, nothing.
        //
        // Deliberately distinct from the dashboard-side fix (a7eca7d3), which
        // handles a page that LOADED and then failed to read sessions. That
        // one cannot help here, because when the page never loads none of its
        // JavaScript runs.
        //
        // Armed where the load is ISSUED rather than only in
        // didStartProvisionalNavigation, because a request that never reaches
        // the network may not produce that callback either.
        static let loadTimeout: TimeInterval = 25
        private var watchdog: DispatchWorkItem?

        func armWatchdog(host: String?) {
            watchdog?.cancel()
            let where_ = host ?? "the server"
            let item = DispatchWorkItem { [weak self] in
                guard let self else { return }
                // Only speak if nothing else already did. A real failure or a
                // successful load both resolve this more accurately.
                guard self.parent.loadError == nil, self.parent.isLoading || self.webView?.url == nil
                else { return }
                self.parent.isLoading = false
                logger.error("Load watchdog fired after \(Int(Coordinator.loadTimeout))s for \(where_)")
                if let webView = self.webView, self.handleFailure(webView, navigation: nil, error: nil) { return }
                self.parent.loadError =
                    "No response from \(where_) after \(Int(Coordinator.loadTimeout))s. "
                    + "The server may be down, or this device may have lost its VPN or "
                    + "Tailscale route to it." + self.noCopySuffix(nil)
            }
            watchdog = item
            DispatchQueue.main.asyncAfter(deadline: .now() + Coordinator.loadTimeout, execute: item)
        }

        func disarmWatchdog() {
            watchdog?.cancel()
            watchdog = nil
        }

        /// The page on screen gets the recorder and notification bridges.
        func takeBridges(_ webView: WKWebView) {
            RecorderBridge.shared.setUp(webView: webView)
            ScreenRecorderBridge.shared.setUp(webView: webView)
            ConverseBridge.shared.setUp(webView: webView)
            NotifyBridge.shared.setUp(webView: webView)
            BluetoothBridge.shared.setUp(webView: webView)
        }

        // JS console → os_log bridge
        func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
            if message.name == "amuxEditMenu" {
                let editing = (message.body as? [String: Any])?["editing"] as? Bool ?? true
                (webView as? AmuxWebView)?.systemMenuWanted = editing
                return
            }
            if message.name == "amuxApp" {
                let op = (message.body as? [String: Any])?["op"] as? String ?? ""
                logger.info("ios_app_bridge op=\(op, privacy: .public) active=\(self.parent.isActive)")
                guard parent.isActive else { return }
                parent.onAppBridge(op)
                return
            }
            if message.name == "amuxScreens" {
                guard parent.isActive else { return }
                ScreensMode.shared.handle(message.body as? [String: Any] ?? [:], from: webView)
                return
            }
            if message.name == "amuxBluetooth" {
                BluetoothBridge.shared.handle(message.body as? [String: Any] ?? [:])
                return
            }
            if message.name == "amuxNotify" {
                NotifyBridge.shared.handle(message.body as? [String: Any] ?? [:])
                return
            }
            if message.name == "amuxRemind" {
                NotifyBridge.shared.remind(message.body as? [String: Any] ?? [:])
                return
            }
            if message.name == "amuxScreenRecorder" {
                ScreenRecorderBridge.shared.handle(message.body as? [String: Any] ?? [:])
                return
            }
            if message.name == "amuxConverse" {
                ConverseBridge.shared.handle(message.body as? [String: Any] ?? [:])
                return
            }
            if message.name == "amuxRecorder" {
                RecorderBridge.shared.handle(message.body as? [String: Any] ?? [:])
                return
            }
            if message.name == "amuxLocation" {
                let op = (message.body as? [String: Any])?["op"] as? String ?? "status"
                Task { @MainActor in
                    let recorder = LocationRecorder.shared
                    switch op {
                    case "enable": recorder.setEnabled(true)
                    case "disable": recorder.setEnabled(false)
                    case "upload": await recorder.upload()
                    case "full": recorder.setMode(.full)
                    case "saver": recorder.setMode(.saver)
                    default: break
                    }
                    self.pushLocationStatus()
                }
                return
            }
            guard let body = message.body as? [String: String],
                  let level = body["level"], let msg = body["message"] else { return }
            switch level {
            case "error": logger.error("[js] \(msg)")
            case "warn":  logger.warning("[js] \(msg)")
            default:      logger.debug("[js] \(msg)")
            }
        }

        // Accept self-signed certs for self-hosted servers
        // (Tailscale, LAN, custom domains — anything that isn't a well-known public CA)
        func webView(_ webView: WKWebView,
                     didReceive challenge: URLAuthenticationChallenge,
                     completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
            guard challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
                  let serverTrust = challenge.protectionSpace.serverTrust else {
                completionHandler(.performDefaultHandling, nil)
                return
            }
            let host = challenge.protectionSpace.host
            // Trust self-signed certs for: Tailscale (.ts.net), local networks,
            // private IPs, and any non-cloud.amux.io host (user-configured servers)
            let isPublicAmux = host.hasSuffix("amux.io")
            if !isPublicAmux {
                completionHandler(.useCredential, URLCredential(trust: serverTrust))
            } else {
                completionHandler(.performDefaultHandling, nil)
            }
        }

        func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
                     decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
            // A link the page marked to download (download attribute, a blob
            // export) is saved to Files, not navigated to (Downloads.swift).
            if navigationAction.shouldPerformDownload {
                decisionHandler(.download)
                return
            }
            // Allow all navigations — OAuth is handled in-place via the gateway JS
            // (window.open override converts popup OAuth to same-window navigation)
            decisionHandler(parent.onNavigationAction(navigationAction))
        }

        // A response the server sends as an attachment, or one the web view
        // cannot show, is a download too.
        func webView(_ webView: WKWebView, decidePolicyFor navigationResponse: WKNavigationResponse,
                     decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void) {
            let cd = (navigationResponse.response as? HTTPURLResponse)?.value(forHTTPHeaderField: "Content-Disposition")
            let save = DownloadPlacement.isAttachment(contentDisposition: cd, canShow: navigationResponse.canShowMIMEType,
                                                      mimeType: navigationResponse.response.mimeType,
                                                      mainFrame: navigationResponse.isForMainFrame)
            decisionHandler(save ? .download : .allow)
        }

        func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
            DownloadSaver.shared.take(download, from: webView)
        }

        func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
            DownloadSaver.shared.take(download, from: webView)
        }

        // Camera and microphone for the configured server (teleprompter
        // recording, dictation). iOS already asked once through the Info.plist
        // usage strings; WebKit's own per-page prompt on top of that would ask
        // again on every load. Any other origin keeps WebKit's prompt.
        func webView(_ webView: WKWebView, requestMediaCapturePermissionFor origin: WKSecurityOrigin,
                     initiatedByFrame frame: WKFrameInfo, type: WKMediaCaptureType,
                     decisionHandler: @escaping (WKPermissionDecision) -> Void) {
            // The switches in Settings > Permissions come first.
            if (type != .camera && !PermissionKind.microphone.allowed()) || (type != .microphone && !PermissionKind.camera.allowed()) {
                logger.info("Media capture \(type.rawValue) refused: switched off in Settings")
                decisionHandler(.deny)
                return
            }
            let own = origin.host == parent.url.host
            logger.info("Media capture \(type.rawValue) requested by \(origin.host): \(own ? "granted" : "prompt")")
            decisionHandler(own ? .grant : .prompt)
        }

        // JavaScript alert / confirm / prompt. A WKUIDelegate that does not
        // implement these makes WebKit skip the panel entirely: prompt() returns
        // null, confirm() false, alert() nothing, with no error anywhere. Every
        // dashboard "New folder" / "New file" in Files did nothing in the app
        // while working in Safari (owner report 2026-10-18).
        private func presenter(for webView: WKWebView) -> UIViewController? {
            var vc = webView.window?.rootViewController
            while let next = vc?.presentedViewController { vc = next }
            return vc
        }

        func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
                     initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping () -> Void) {
            guard let vc = presenter(for: webView) else {
                logger.error("JS alert dropped: no view controller to present from")
                completionHandler(); return
            }
            let a = UIAlertController(title: nil, message: message, preferredStyle: .alert)
            a.addAction(UIAlertAction(title: "OK", style: .default) { _ in completionHandler() })
            vc.present(a, animated: true)
        }

        func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
                     initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (Bool) -> Void) {
            guard let vc = presenter(for: webView) else {
                logger.error("JS confirm dropped: no view controller to present from")
                completionHandler(false); return
            }
            let a = UIAlertController(title: nil, message: message, preferredStyle: .alert)
            a.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in completionHandler(false) })
            a.addAction(UIAlertAction(title: "OK", style: .default) { _ in completionHandler(true) })
            vc.present(a, animated: true)
        }

        func webView(_ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String,
                     defaultText: String?, initiatedByFrame frame: WKFrameInfo,
                     completionHandler: @escaping (String?) -> Void) {
            guard let vc = presenter(for: webView) else {
                logger.error("JS prompt dropped: no view controller to present from")
                completionHandler(nil); return
            }
            let a = UIAlertController(title: nil, message: prompt, preferredStyle: .alert)
            a.addTextField { $0.text = defaultText }
            a.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in completionHandler(nil) })
            a.addAction(UIAlertAction(title: "OK", style: .default) { _ in completionHandler(a.textFields?.first?.text) })
            vc.present(a, animated: true)
        }

        // Handle window.open — navigate in same webview instead of dropping
        func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                     for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
            if let url = navigationAction.request.url {
                webView.load(URLRequest(url: url))
            }
            return nil
        }

        func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
            parent.isLoading = true
            parent.loadError = nil
            armWatchdog(host: webView.url?.host ?? parent.url.host)
            logger.debug("Navigation started: \(webView.url?.absoluteString ?? "nil")")
        }

        // Every main-frame page change, including a back swipe, commits here.
        func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
            ScreensMode.shared.pageGone(webView)
            let scheme = webView.url?.scheme?.lowercased()
            showingDashboard = (scheme == "http" || scheme == "https")
                && DashboardPage.isDashboard(webView.url, server: parent.url)
            let off = !DashboardPage.isDashboard(webView.url, server: parent.url)
            if off != parent.offDashboard {
                logger.info("Page is \(off ? "off" : "back on") the dashboard: \(webView.url?.absoluteString ?? "nil")")
            }
            parent.offDashboard = off
        }

        func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
            disarmWatchdog()
            parent.isLoading = false
            // A navigation that "finishes" on about:blank did NOT reach the
            // server; WebKit parks unreachable loads there. Reporting success
            // is what left the screen blank and silent, so say it plainly and
            // reuse the overlay that already exists for unreachable servers.
            if webView.url.map({ $0.absoluteString == "about:blank" }) == true,
               parent.url.absoluteString != "about:blank" {
                if handleFailure(webView, navigation: navigation, error: nil) {
                    refreshControl?.endRefreshing()
                    return
                }
                parent.loadError =
                    "Could not load \(parent.url.host ?? "the server"). The server may be "
                    + "down, or this device may have lost its VPN or Tailscale route to it."
                logger.error("Navigation parked on about:blank for \(self.parent.url.absoluteString)")
                refreshControl?.endRefreshing()
                return
            }
            parent.loadError = nil
            parent.canGoBack = webView.canGoBack
            parent.canGoForward = webView.canGoForward
            refreshControl?.endRefreshing()
            logger.info("Navigation finished: \(webView.url?.absoluteString ?? "nil")")
            if navigation != nil && navigation === savedCopyNavigation {
                let savedAt = OfflineCopy.savedAt(server: parent.url, defaults: AmuxStore.defaults)
                parent.offline = OfflineCopy.Badge(savedAt: savedAt, since: Date())
                logger.info("offline_load verdict=saved_copy_shown host=\(self.parent.url.host ?? "-", privacy: .public) saved_at=\(savedAt?.description ?? "-", privacy: .public)")
                startReconnectProbe()
                probeServer(reason: "loaded")
            } else if showingDashboard {
                // Reached the server: this is the copy WebKit now holds.
                OfflineCopy.recordOnlineLoad(server: parent.url, at: Date(), defaults: AmuxStore.defaults)
                if parent.offline != nil {
                    stopReconnectProbe()
                    parent.offline = nil
                }
                reportPendingTermination(webView)
                shareDoorSession(webView)
            }
            lastFinishAt = Date()
        }

        /// Hand the door's sign-in to the share extension (DoorSession). The
        /// dashboard just loaded from the server, so WebKit holds the current
        /// cookies; on a server without a door this stores nothing.
        private func shareDoorSession(_ webView: WKWebView) {
            guard let host = webView.url?.host ?? parent.url.host else { return }
            webView.configuration.websiteDataStore.httpCookieStore.getAllCookies { cookies in
                let pairs = DoorSession.pairs(from: cookies, host: host)
                let status = DoorSession.save(pairs, host: host)
                logger.info("door_session verdict=\(pairs.isEmpty ? "none" : (status == errSecSuccess ? "shared" : "keychain_failed"), privacy: .public) host=\(host, privacy: .public) cookies=\(pairs.count) status=\(status)")
            }
        }

        /// Send the killed page's beacon from the page that replaced it.
        private func reportPendingTermination(_ webView: WKWebView) {
            guard let beacon = pendingTermination,
                  let data = try? JSONSerialization.data(withJSONObject: beacon),
                  let json = String(data: data, encoding: .utf8) else { return }
            pendingTermination = nil
            let js = "(function(){try{fetch((typeof API!=='undefined'?API:'')+'/api/client-debug',{method:'POST',"
                + "headers:{'Content-Type':'application/json'},keepalive:true,body:JSON.stringify(\(json))})"
                + ".catch(function(){});}catch(e){}})()"
            webView.evaluateJavaScript(js)
        }

        func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
            disarmWatchdog()
            parent.isLoading = false
            refreshControl?.endRefreshing()
            let nsError = error as NSError
            logger.error("Navigation failed: \(error.localizedDescription)")
            if DownloadPlacement.isPluginHandledLoad(nsError) {
                logger.info("ios_plugin_load verdict=not_a_failure where=did_fail url=\(webView.url?.absoluteString ?? "nil", privacy: .public)")
                return
            }
            // Don't show cancellation errors (e.g. user tapped a link before page loaded)
            if nsError.code != NSURLErrorCancelled,
               !handleFailure(webView, navigation: navigation, error: nsError) {
                parent.loadError = error.localizedDescription + noCopySuffix(nsError)
            }
        }

        func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
            disarmWatchdog()
            parent.isLoading = false
            refreshControl?.endRefreshing()
            let nsError = error as NSError
            logger.error("Provisional navigation failed: \(error.localizedDescription) url=\(webView.url?.absoluteString ?? "nil")")
            if DownloadPlacement.isPluginHandledLoad(nsError) {
                logger.info("ios_plugin_load verdict=not_a_failure where=did_fail_provisional url=\(webView.url?.absoluteString ?? "nil", privacy: .public)")
                return
            }
            if nsError.code != NSURLErrorCancelled,
               !handleFailure(webView, navigation: navigation, error: nsError) {
                parent.loadError = error.localizedDescription + noCopySuffix(nsError)
            }
        }

        func webView(_ webView: WKWebView, didReceiveServerRedirectForProvisionalNavigation navigation: WKNavigation!) {
            logger.debug("Server redirect → \(webView.url?.absoluteString ?? "nil")")
        }

        /// A page whose process iOS killed (usually memory) cannot report
        /// itself; the next page load does. Owner, 2026-12-12: "when i scroll
        /// to the right on the board the ios app just breaks", which left no
        /// trace on the server until this beacon.
        private var pendingTermination: [String: Any]?
        private var lastFinishAt: Date?

        func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
            logger.fault("WebContent process terminated — reloading")
            ScreensMode.shared.pageGone(webView)
            pendingTermination = ["kind": "ios-webcontent-terminated", "verdict": "page_process_killed",
                                  "view": webView.url?.fragment ?? "",
                                  "page_up_s": lastFinishAt.map { Int(Date().timeIntervalSince($0)) } ?? -1,
                                  "measured": true, "n_considered": 1]
            // The page is gone, so an offline reload falls back to the saved
            // copy instead of keeping a page that no longer exists.
            showingDashboard = false
            triedSavedCopy = false
            savedCopyNavigation = nil
            webView.reload()
            armWatchdog(host: webView.url?.host ?? parent.url.host)
        }

        @objc func handleTwoFingerTap(_ sender: UITapGestureRecognizer) {
            // On a remote computer two fingers are a right click.
            guard sender.state == .ended, !ScreensMode.shared.on else { return }
            logger.info("two-finger tap: opening Settings")
            parent.onSettingsGesture()
        }

        func gestureRecognizer(_ gestureRecognizer: UIGestureRecognizer,
                               shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer) -> Bool { true }

        /// THE DASHBOARD HAS NO PULL-TO-REFRESH. It scrolls inside its own
        /// panes, so the web view's outer scroll view always sits at its top:
        /// every downward drag a pane did not take (a list already at its top,
        /// a drag that starts on the header) pulled the whole page and reloaded
        /// it (owner, 2026-12-22: "scroll down from the top keeps hijacking").
        /// The page reconnects by itself (watchdog, reconnect probe), so the
        /// pull stays only where a reload is the way out: offline, an error,
        /// or a page that is not the dashboard. The outer bounce goes with it,
        /// so a drag at the top no longer drags the whole page.
        func applyPull(_ webView: WKWebView, wanted: Bool) {
            guard PullRefresh.set(webView.scrollView, refresh: refreshControl, wanted: wanted) else { return }
            logger.info("verdict=pull_refresh_\(wanted ? "on" : "off", privacy: .public) host=\(webView.url?.host ?? "-", privacy: .public)")
        }

        @objc func handleRefresh(_ sender: UIRefreshControl) {
            logger.info("verdict=pull_refresh_reload host=\(self.webView?.url?.host ?? "-", privacy: .public)")
            triedSavedCopy = false
            webView?.reload()
            armWatchdog(host: webView?.url?.host ?? parent.url.host)
        }
    }
}

/// Trusts a self-hosted server's certificate for the reconnect probe, by the
/// same rule the web view's own challenge handler uses: anything that is not
/// an amux.io host (Tailscale, LAN, a custom domain) may be self-signed.
final class SelfHostedTrust: NSObject, URLSessionDelegate {
    func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        if challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
           !challenge.protectionSpace.host.hasSuffix("amux.io"),
           let trust = challenge.protectionSpace.serverTrust {
            completionHandler(.useCredential, URLCredential(trust: trust))
        } else {
            completionHandler(.performDefaultHandling, nil)
        }
    }
}

// Exposed for back/forward control from ContentView
extension WebView {
    static func goBack(in webView: WKWebView?) { webView?.goBack() }
    static func goForward(in webView: WKWebView?) { webView?.goForward() }
}


/// The dashboard's web view. Selecting page text drew iOS's Copy / Look Up /
/// Translate bar on top of amux's own selection toolbar (Look up, Copy, Read
/// aloud, Pin), which already covers those (owner, 2026-12-12: "get rid of
/// this default thing in ios too"). The system menu is dropped while the
/// selection is page text and kept for anything the owner edits, where it
/// carries Paste. Unknown state keeps it.
final class AmuxWebView: WKWebView {
    var systemMenuWanted = true {
        didSet {
            if oldValue != systemMenuWanted {
                logger.debug("edit_menu verdict=\(self.systemMenuWanted ? "system" : "amux_only", privacy: .public)")
            }
        }
    }

    /// Posts `editing: false` only for a non-empty selection of page text with
    /// no editable element focused, and `true` otherwise.
    static let selectionScript = """
    (function(){
      var last = null;
      function editable(el){ return !!el && (el.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName)); }
      function state(){
        if (editable(document.activeElement)) return true;
        var s = document.getSelection();
        if (!s || !s.rangeCount || s.isCollapsed) return true;
        var n = s.anchorNode, el = n && (n.nodeType === 1 ? n : n.parentElement);
        return !el || !!el.closest('input,textarea,[contenteditable]:not([contenteditable="false"])');
      }
      function post(){
        var e = state();
        if (e === last) return;
        last = e;
        try { window.webkit.messageHandlers.amuxEditMenu.postMessage({editing: e}); } catch (x) {}
      }
      document.addEventListener('selectionchange', post, true);
      document.addEventListener('focusin', post, true);
      document.addEventListener('focusout', function(){ setTimeout(post, 0); }, true);
    })();
    """

    override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
        systemMenuWanted ? super.canPerformAction(action, withSender: sender) : false
    }

    /// Over page text the menu is emptied, WebKit's own "Copy Link with
    /// Highlight" menu included: removing the standard identifiers alone left
    /// that item as the only one (owner, 2026-12-23, Outbound on his iPhone).
    /// In a text box the system menu stays, Copy and Paste with it, minus that
    /// item (EditMenuFilter). Logs `edit_menu verdict=` with what was removed.
    override func buildMenu(with builder: UIMenuBuilder) {
        super.buildMenu(with: builder)
        let before = builder.menu(for: .root)?.children.count ?? 0
        if systemMenuWanted {
            builder.replaceChildren(ofMenu: .root) { EditMenuFilter.dropLinkWithHighlight($0) }
        } else {
            for menu: UIMenu.Identifier in [.standardEdit, .lookup, .share, .learn, .replace, .format, .speech] {
                builder.remove(menu: menu)
            }
            builder.replaceChildren(ofMenu: .root) { _ in [] }
        }
        let after = builder.menu(for: .root)?.children.count ?? 0
        logger.debug("edit_menu verdict=built mode=\(self.systemMenuWanted ? "system" : "amux_only", privacy: .public) root_before=\(before) root_after=\(after)")
    }
}
