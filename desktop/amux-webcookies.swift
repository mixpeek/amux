// WebKit's cookies for the app's own native calls to the server.
//
// A server behind a sign-in proxy (Cloudflare Access) lets a request through
// only with the proxy's cookie (CF_Authorization), which the sign-in leaves in
// WebKit's store when it completes inside a dashboard window. URLSession shares
// none of WebKit's state, so every native call (pins, the Dock badge, the menu
// bar, workspaces, Computer Use, recorder uploads) was answered by the proxy's
// login redirect and the app showed nothing (docs/remote-access/cloudflare.md,
// "Apps", until 2026-12-16). Each of those requests now carries the cookies
// WebKit would send to the same URL. The owner token still comes from the page
// (AppDelegate.withAPIToken), so no credential is stored by the app itself.
import Foundation
import WebKit

final class WebCookies: NSObject, WKHTTPCookieStoreObserver {
    static let shared = WebCookies()
    private let lock = NSLock()
    private var cookies: [HTTPCookie] = []

    /// Main thread, once at launch: read the store and follow its changes, so a
    /// sign-in in any window reaches the next native call.
    func start() {
        let store = WKWebsiteDataStore.default().httpCookieStore
        store.add(self)
        reload(store)
    }

    func cookiesDidChange(in cookieStore: WKHTTPCookieStore) { reload(cookieStore) }

    private func reload(_ store: WKHTTPCookieStore) {
        store.getAllCookies { [weak self] all in
            guard let self = self else { return }
            self.lock.lock()
            self.cookies = all
            self.lock.unlock()
        }
    }

    /// The Cookie header WebKit would send to `url`, or nil. Safe on any thread.
    func header(for url: URL) -> String? {
        lock.lock()
        let all = cookies
        lock.unlock()
        let m = WebCookies.matching(all, url, now: Date())
        return m.isEmpty ? nil : HTTPCookie.requestHeaderFields(with: m)["Cookie"]
    }

    /// RFC 6265 matching: unexpired, Secure only over https, the domain (a
    /// host-only cookie names exactly its host; a leading dot covers
    /// subdomains), and the path on a segment boundary.
    static func matching(_ all: [HTTPCookie], _ url: URL, now: Date) -> [HTTPCookie] {
        guard let host = url.host?.lowercased() else { return [] }
        let path = url.path.isEmpty ? "/" : url.path
        return all.filter { c in
            if let e = c.expiresDate, e <= now { return false }
            if c.isSecure && url.scheme?.lowercased() != "https" { return false }
            let d = c.domain.lowercased()
            let domainOK = d.hasPrefix(".") ? (host == String(d.dropFirst()) || host.hasSuffix(d)) : host == d
            let cp = c.path.isEmpty ? "/" : c.path
            let pathOK = path == cp || path.hasPrefix(cp.hasSuffix("/") ? cp : cp + "/")
            return domainOK && pathOK
        }
    }
}

/// A sign-in proxy's login site belongs in the app's window, not the default
/// browser: the cookie its sign-in leaves must land in WebKit's store, where the
/// pages and the native calls read it. Owner, 2026-12-16: the login opened in
/// the browser, signed in there, and the app stayed signed out. A login host
/// is only one the SERVER redirected to: a native call's redirect (AppDelegate
/// .api) or a window's load of the server redirected off it. Any
/// `*.cloudflareaccess.com` used to match, and anyone can register a team, so
/// a link to one in a page stayed in the app's window, which has no address
/// bar (security audit, 2026-12-16).
enum SigninSite {
    static func matches(_ url: URL, learned: Set<String>) -> Bool {
        guard url.scheme?.lowercased() == "https", let host = url.host?.lowercased() else { return false }
        return learned.contains(host)
    }
}

/// Native calls carry the owner's credentials in hand-set headers (the bearer,
/// WebKit's cookies), and URLSession would carry them across a redirect to
/// another host. A redirect stays on the same scheme, host and port, or it is
/// not followed: the caller gets the 3xx and its Location (a sign-in proxy's
/// login, read as "sign-in needed"). Security audit, 2026-12-16.
final class SameHostRedirects: NSObject, URLSessionTaskDelegate {
    static let shared = SameHostRedirects()

    static func allowed(from: URL?, to: URL?) -> Bool {
        guard let a = from, let b = to, let ah = a.host?.lowercased(), let bh = b.host?.lowercased() else { return false }
        let port = { (u: URL) in u.port ?? (u.scheme?.lowercased() == "http" ? 80 : 443) }
        return a.scheme?.lowercased() == b.scheme?.lowercased() && ah == bh && port(a) == port(b)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        if SameHostRedirects.allowed(from: task.originalRequest?.url, to: request.url) {
            completionHandler(request)
        } else {
            NSLog("amux-desktop: verdict=native_redirect_refused from=%@ to=%@", task.originalRequest?.url?.host ?? "-", request.url?.host ?? "-")
            completionHandler(nil)
        }
    }
}

extension URLSessionTask {
    /// Resume with redirects held to the request's own host (SameHostRedirects).
    /// For every task that carries the owner's credentials.
    func resumeSameHost() {
        delegate = SameHostRedirects.shared
        resume()
    }
}

extension HTTPURLResponse {
    /// Where a 3xx points, resolved against the request.
    var redirectTarget: URL? {
        guard (300..<400).contains(statusCode), let loc = value(forHTTPHeaderField: "Location") else { return nil }
        return URL(string: loc, relativeTo: url)?.absoluteURL
    }
}

extension URLRequest {
    /// Send WebKit's cookies for this URL. Call after setting the URL.
    mutating func addWebCookies() {
        guard let u = url, let h = WebCookies.shared.header(for: u) else { return }
        httpShouldHandleCookies = false
        setValue(h, forHTTPHeaderField: "Cookie")
    }
}
