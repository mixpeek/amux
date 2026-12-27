// The page's navigator.geolocation, answered by the app through Core Location.
// Shared by the Mac app (desktop/build-desktop.sh) and the iPhone app.
//
// Why (owner, 2026-12-26: "Could not get your location: User denied
// Geolocation"): WebKit in a Mac app has no location source and refuses every
// request, without asking macOS, so the Map's locate button could never work.
// On the iPhone WebKit asked a second, per-page question after iOS's own.
// Here the app asks once, under its own name, and its Location switch
// (Settings > Permissions) decides for every page.
//
// Only a page on one of the owner's saved servers is answered. Any other page
// gets WebKit's own behaviour, unless the Location switch is off.
//
// Log signals: verdict=geo_asked|geo_answered|geo_access|geo_refused|geo_failed.

import CoreLocation
import WebKit
import os

private let geoLog = Logger(subsystem: "io.amux.app", category: "Geo")

let geoBridgeJS = """
(function () {
  var h = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.amuxGeo;
  var old = navigator.geolocation;
  if (!h || window.__amuxGeo) return;
  var run = Math.random().toString(36).slice(2), next = 1, reqs = {};
  function num(v) { v = Number(v); return isFinite(v) && v >= 0 ? v : -1; }
  function ask(op, ok, fail, o) {
    if (typeof ok !== 'function') throw new TypeError('A success callback is required');
    o = o || {};
    var n = next++, id = run + ':' + n;
    reqs[id] = { op: op, ok: ok, fail: fail, o: o };
    h.postMessage({ op: op, id: id, high: !!o.enableHighAccuracy, maxAge: o.maximumAge === Infinity ? 1e12 : Math.max(0, num(o.maximumAge)),
                    timeout: o.timeout === undefined ? -1 : num(o.timeout) });
    return n;
  }
  window.__amuxGeo = function (id, m) {
    var r = reqs[id];
    if (!r) return 0;
    if (m.foreign) {
      if (r.op === 'watch') { if (old) r.old = old.watchPosition(r.ok, r.fail, r.o); }
      else { delete reqs[id]; if (r.op === 'get') { if (old) old.getCurrentPosition(r.ok, r.fail, r.o); } else r.ok(null); }
      return 1;
    }
    if (r.op !== 'watch') delete reqs[id];
    if (r.op === 'state') { r.ok(m.state); return 1; }
    if (m.code) {
      var e = { code: m.code, message: m.message, PERMISSION_DENIED: 1, POSITION_UNAVAILABLE: 2, TIMEOUT: 3 };
      if (typeof r.fail === 'function') setTimeout(function () { r.fail(e); }, 0);
      return 1;
    }
    var p = { coords: m.coords, timestamp: m.timestamp };
    setTimeout(function () { r.ok(p); }, 0);
    return 1;
  };
  var geo = {
    getCurrentPosition: function (ok, fail, o) { ask('get', ok, fail, o); },
    watchPosition: function (ok, fail, o) { return ask('watch', ok, fail, o); },
    clearWatch: function (n) {
      var id = run + ':' + n, r = reqs[id];
      if (!r) return;
      delete reqs[id];
      if (r.old !== undefined) old.clearWatch(r.old); else h.postMessage({ op: 'clear', id: id });
    }
  };
  Object.defineProperty(navigator, 'geolocation', { configurable: true, value: geo });
  var p = navigator.permissions, q = p && p.query && p.query.bind(p);
  if (q) p.query = function (d) {
    if (!d || d.name !== 'geolocation') return q(d);
    return new Promise(function (done, no) {
      ask('state', function (s) {
        if (s === null) { q(d).then(done, no); return; }
        done({ name: 'geolocation', state: s, onchange: null, addEventListener: function () {}, removeEventListener: function () {} });
      });
    });
  };
})();
"""

final class GeoBridge: NSObject, WKScriptMessageHandler, CLLocationManagerDelegate {
    static let shared = GeoBridge()

    enum Access: String { case on, off, ask }

    /// Whether a page's origin is one of the owner's servers.
    var isOwnPage: (URL) -> Bool = { _ in false }
    /// The app's own Location switch.
    var switchedOn: () -> Bool = { true }
    /// What a refused page is told: where the switch is.
    var offMessage = "Location is off for Amux"
    /// Bring the app forward before the system asks.
    var beforeAsking: () -> Void = {}
    /// The system's answer changed.
    var onChange: () -> Void = {}
    /// A Mac test copy's stand-ins, so a test neither reads nor asks for the owner's location.
    var testAccess: (() -> Access)?
    var testFix: CLLocation?

    private struct Request {
        weak var page: WKWebView?
        let frame: WKFrameInfo
        let watch: Bool, high: Bool
        let maxAge: Double, timeout: Double
        var begun = false, answered = false
    }
    private var requests: [String: Request] = [:]
    private var askers: [(Bool) -> Void] = []
    private var last: CLLocation?
    private var running = false
    private lazy var manager: CLLocationManager = {
        let m = CLLocationManager()
        m.delegate = self
        return m
    }()

    func install(_ cfg: WKWebViewConfiguration) {
        let ucc = cfg.userContentController
        if !ucc.userScripts.contains(where: { $0.source == geoBridgeJS }) {
            ucc.addUserScript(WKUserScript(source: geoBridgeJS, injectionTime: .atDocumentStart, forMainFrameOnly: false))
        }
        ucc.removeScriptMessageHandler(forName: "amuxGeo")
        ucc.add(self, name: "amuxGeo")
    }

    // MARK: - Access

    /// What the system allows. Asks for nothing.
    var access: Access {
        if let testAccess { return testAccess() }
        switch manager.authorizationStatus {
        case .notDetermined: return .ask
        case .denied, .restricted: return .off
        default: return .on
        }
    }

    /// Shows the system's question when it was never answered. `done` runs on the main thread.
    func requestAccess(_ done: @escaping (Bool) -> Void) {
        guard access == .ask else { done(access == .on); return }
        askers.append(done)
        ask()
    }

    private func ask() {
        note("verdict=geo_asked")
        guard testAccess == nil else { return }
        beforeAsking()
        manager.requestWhenInUseAuthorization()
    }

    /// The switch or the system's answer changed: settle whatever was waiting.
    func accessChanged() {
        let now = access
        if now != .ask {
            let waiting = askers
            askers = []
            waiting.forEach { $0(now == .on) }
        }
        for (id, r) in requests {
            if !switchedOn() || now == .off { refuse(id) } else if now == .on, !r.begun { begin(id) }
        }
        run()
    }

    // MARK: - The page

    func userContentController(_ c: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let d = message.body as? [String: Any], let op = d["op"] as? String, let id = d["id"] as? String,
              let page = message.webView else { return }
        if op == "clear" { requests[id] = nil; run(); return }
        requests[id] = Request(page: page, frame: message.frameInfo, watch: op == "watch", high: d["high"] as? Bool ?? false,
                               maxAge: (d["maxAge"] as? Double ?? 0) / 1000, timeout: (d["timeout"] as? Double ?? -1) / 1000)
        let o = message.frameInfo.securityOrigin
        let host = o.host.contains(":") && !o.host.hasPrefix("[") ? "[\(o.host)]" : o.host
        let from = URL(string: "\(o.protocol)://\(host)" + (o.port > 0 ? ":\(o.port)" : ""))
        let own = from.map(isOwnPage) ?? false
        if switchedOn(), !own { send(id, ["foreign": true], finished: true); return }
        if op == "state" {
            let s = !switchedOn() || access == .off ? "denied" : access == .on ? "granted" : "prompt"
            send(id, ["state": s], finished: true)
            return
        }
        guard switchedOn() else { refuse(id); return }
        switch access {
        case .on: begin(id)
        case .off: refuse(id)
        case .ask: ask()
        }
    }

    private func refuse(_ id: String) {
        note("verdict=geo_refused switch=\(switchedOn() ? "on" : "off") system=\(access.rawValue)")
        send(id, ["code": 1, "message": offMessage], finished: true)
    }

    private func begin(_ id: String) {
        guard var r = requests[id] else { return }
        r.begun = true
        requests[id] = r
        if let last, -last.timestamp.timeIntervalSinceNow <= r.maxAge { deliver(last, to: id) }
        guard requests[id] != nil else { return }
        // The page's own limit counts from here, as in a browser; without one, half a minute.
        let limit = r.timeout >= 0 ? r.timeout : 30
        DispatchQueue.main.asyncAfter(deadline: .now() + limit) { [weak self] in
            guard let self, let r = self.requests[id], !r.answered else { return }
            self.note("verdict=geo_failed reason=timeout after_s=\(Int(limit))")
            self.send(id, ["code": 3, "message": "This device did not find its location in time"], finished: !r.watch)
            self.run()
        }
        run()
    }

    private func deliver(_ l: CLLocation, to id: String) {
        guard let r = requests[id], r.begun else { return }
        func known(_ v: Double, _ ok: Bool) -> Any { ok ? v : NSNull() }
        if !r.answered {
            requests[id]?.answered = true
            note("verdict=geo_answered watch=\(r.watch ? 1 : 0) accuracy_m=\(Int(l.horizontalAccuracy))")
        }
        send(id, ["timestamp": (l.timestamp.timeIntervalSince1970 * 1000).rounded(), "coords": [
            "latitude": l.coordinate.latitude, "longitude": l.coordinate.longitude, "accuracy": l.horizontalAccuracy,
            "altitude": known(l.altitude, l.verticalAccuracy > 0), "altitudeAccuracy": known(l.verticalAccuracy, l.verticalAccuracy > 0),
            "heading": known(l.course, l.course >= 0), "speed": known(l.speed, l.speed >= 0)] as [String: Any]], finished: !r.watch)
    }

    /// Answers in the frame that asked. A page that has gone (closed, reloaded) ends its request.
    private func send(_ id: String, _ m: [String: Any], finished: Bool) {
        guard let r = requests[id] else { return }
        if finished { requests[id] = nil }
        guard let page = r.page, let d = try? JSONSerialization.data(withJSONObject: m), let json = String(data: d, encoding: .utf8),
              let i = try? JSONEncoder().encode(id), let key = String(data: i, encoding: .utf8) else { requests[id] = nil; return }
        page.evaluateJavaScript("window.__amuxGeo ? window.__amuxGeo(\(key), \(json)) : 0", in: r.frame, in: .page) { [weak self] res in
            if case .success(let v) = res, (v as? Int) == 1 { return }
            if self?.requests.removeValue(forKey: id) != nil { self?.run() }
        }
    }

    // MARK: - Core Location

    /// On only while a page is waiting or watching.
    private func run() {
        requests = requests.filter { $0.value.page != nil }
        let live = requests.values.filter(\.begun)
        if testAccess != nil {
            if let f = testFix, !live.isEmpty { fixed(f) }
            return
        }
        if live.isEmpty {
            if running { manager.stopUpdatingLocation(); running = false }
            return
        }
        manager.desiredAccuracy = live.contains(where: \.high) ? kCLLocationAccuracyBest : kCLLocationAccuracyHundredMeters
        if !running { running = true; manager.startUpdatingLocation() }
    }

    private func fixed(_ l: CLLocation) {
        last = l
        for (id, r) in requests where r.begun && !(testAccess != nil && r.answered) {
            // Core Location's first answer can be an old one it kept.
            if -l.timestamp.timeIntervalSinceNow <= max(r.maxAge, 15) { deliver(l, to: id) }
        }
    }

    func locationManager(_ manager: CLLocationManager, didUpdateLocations locations: [CLLocation]) {
        if let l = locations.last { fixed(l); run() }
    }

    func locationManager(_ manager: CLLocationManager, didFailWithError error: Error) {
        // "Unknown" is Core Location still looking; the request's own limit ends the wait.
        if (error as? CLError)?.code == .locationUnknown { return }
        note("verdict=geo_failed reason=\((error as NSError).domain)_\((error as NSError).code)")
        if (error as? CLError)?.code == .denied { accessChanged(); return }
        for (id, r) in requests where r.begun {
            send(id, ["code": 2, "message": error.localizedDescription], finished: !r.watch)
        }
        run()
    }

    func locationManagerDidChangeAuthorization(_ manager: CLLocationManager) {
        note("verdict=geo_access system=\(access.rawValue)")
        accessChanged()
        onChange()
    }

    private func note(_ s: String) {
        #if os(macOS)
        dlog(s)
        #else
        geoLog.info("\(s, privacy: .public)")
        #endif
    }
}
