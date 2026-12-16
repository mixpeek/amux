// The Mac app signs in through the person's own browser, and the browser hands
// the sign-in back (owner, 2026-12-16: a login inside the app's window has no
// password manager; "deep link back to it rather than go to the browser").
//
// ASWebAuthenticationSession runs the sign-in in the default browser's context
// (its password manager, its existing sign-ins) and gives the callback
// (amux-handoff://done?...) to this app alone, so the app needs no URL scheme
// of its own (Amux Dev has none). The server side is
// crates/amux-server/src/api/desktop_handoff.rs: it confirms with the person,
// then seals amux's owner session cookie, and behind Cloudflare Access the
// verified Access token, to the one-time X25519 key made here. Opened with that
// key, both become cookies in WebKit's store, which the windows and the native
// calls (amux-webcookies.swift) send.
import AppKit
import AuthenticationServices
import CryptoKit
import Foundation
import WebKit

final class BrowserSignin: NSObject, ASWebAuthenticationPresentationContextProviding {
    static let scheme = "amux-handoff"
    static let info = Data("amux-desktop-handoff-v1".utf8)

    private var session: ASWebAuthenticationSession?
    private weak var anchor: NSWindow?
    var busy: Bool { session != nil }

    struct Handoff: Equatable {
        let ownerSession: String
        let cfAuthorization: String?
    }

    /// The code the app and the confirmation page both show, from the app's
    /// one-time public key: SHA-256, the first four bytes as a number, its last
    /// six digits. Another program starting its own hand-off has another key,
    /// so the page shows another code (security audit, 2026-12-16).
    static func code(for publicKey: Data) -> String {
        let n = SHA256.hash(data: publicKey).prefix(4).reduce(UInt32(0)) { $0 << 8 | UInt32($1) } % 1_000_000
        let s = String(format: "%06u", n)
        return s.prefix(3) + " " + s.suffix(3)
    }

    /// Start a browser sign-in for `server`. `shown(code)` runs at once with
    /// the code to show; `done(ok, why)` runs on the main thread after the
    /// cookies are in WebKit's store (or it failed).
    func start(server: URL, window: NSWindow?, shown: (String) -> Void = { _ in }, done: @escaping (Bool, String) -> Void) {
        let key = Curve25519.KeyAgreement.PrivateKey()
        shown(BrowserSignin.code(for: key.publicKey.rawRepresentation))
        var raw = [UInt8](repeating: 0, count: 24)
        _ = SecRandomCopyBytes(kSecRandomDefault, raw.count, &raw)
        let state = BrowserSignin.b64url(Data(raw))
        guard var c = URLComponents(url: server, resolvingAgainstBaseURL: false) else { done(false, "bad_server"); return }
        c.path = "/desktop/handoff"
        c.queryItems = [URLQueryItem(name: "state", value: state),
                        URLQueryItem(name: "key", value: BrowserSignin.b64url(key.publicKey.rawRepresentation))]
        guard let url = c.url else { done(false, "bad_server"); return }
        anchor = window
        let s = ASWebAuthenticationSession(url: url, callbackURLScheme: BrowserSignin.scheme) { [weak self] callback, error in
            DispatchQueue.main.async {
                self?.session = nil
                guard let callback = callback else {
                    let cancelled = (error as? ASWebAuthenticationSessionError)?.code == .canceledLogin
                    done(false, cancelled ? "cancelled" : "error: \(error?.localizedDescription ?? "-")")
                    return
                }
                guard let h = BrowserSignin.open(callback: callback, state: state, key: key, now: Date()) else {
                    done(false, "unreadable_handoff")
                    return
                }
                let store = WKWebsiteDataStore.default().httpCookieStore
                let group = DispatchGroup()
                for cookie in BrowserSignin.cookies(for: server, h, now: Date()) {
                    group.enter()
                    store.setCookie(cookie) { group.leave() }
                }
                group.notify(queue: .main) { done(true, h.cfAuthorization == nil ? "owner_session" : "owner_session+cf_access") }
            }
        }
        s.presentationContextProvider = self
        s.prefersEphemeralWebBrowserSession = false   // the browser's own sign-ins and password manager
        session = s
        if !s.start() {
            session = nil
            done(false, "did_not_start")
        }
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        anchor ?? NSApp.keyWindow ?? NSApp.windows.first ?? NSWindow()
    }

    static func b64url(_ d: Data) -> String {
        d.base64EncodedString().replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    static func unb64url(_ s: String) -> Data? {
        var t = s.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        while t.count % 4 != 0 { t += "=" }
        return Data(base64Encoded: t)
    }

    /// Open the server's box: the state must be this sign-in's, the box must
    /// open with this sign-in's key, and it must not have expired.
    static func open(callback: URL, state: String, key: Curve25519.KeyAgreement.PrivateKey, now: Date) -> Handoff? {
        guard callback.scheme == scheme,
              let q = URLComponents(url: callback, resolvingAgainstBaseURL: false)?.queryItems,
              q.first(where: { $0.name == "state" })?.value == state,
              let boxText = q.first(where: { $0.name == "box" })?.value,
              let box = unb64url(boxText), box.count > 32 + 12 + 16 else { return nil }
        do {
            let epk = try Curve25519.KeyAgreement.PublicKey(rawRepresentation: box.prefix(32))
            let shared = try key.sharedSecretFromKeyAgreement(with: epk)
            let k = shared.hkdfDerivedSymmetricKey(using: SHA256.self, salt: Data(state.utf8), sharedInfo: info, outputByteCount: 32)
            let sealed = try AES.GCM.SealedBox(combined: box.dropFirst(32))
            let plain = try AES.GCM.open(sealed, using: k, authenticating: info)
            guard let j = try JSONSerialization.jsonObject(with: plain) as? [String: Any],
                  (j["v"] as? Int) == 1, (j["state"] as? String) == state,
                  let exp = j["exp"] as? Double, exp > now.timeIntervalSince1970,
                  let owner = j["owner_session"] as? String, !owner.isEmpty else { return nil }
            return Handoff(ownerSession: owner, cfAuthorization: (j["cf_authorization"] as? String).flatMap { $0.isEmpty ? nil : $0 })
        } catch {
            return nil
        }
    }

    /// The cookies a browser signed in to `server` holds: amux's owner session
    /// (30 days, HttpOnly, as the server sets it) and Access's token until its
    /// own expiry.
    static func cookies(for server: URL, _ h: Handoff, now: Date) -> [HTTPCookie] {
        guard let host = server.host?.lowercased() else { return [] }
        func make(_ name: String, _ value: String, _ expires: Date) -> HTTPCookie? {
            HTTPCookie(properties: [.name: name, .value: value, .domain: host, .path: "/", .secure: "TRUE",
                                    .expires: expires, HTTPCookiePropertyKey("HttpOnly"): "TRUE"])
        }
        var out: [HTTPCookie] = []
        if let c = make("__Host-amux_owner", h.ownerSession, now.addingTimeInterval(30 * 86400)) { out.append(c) }
        if let t = h.cfAuthorization, let c = make("CF_Authorization", t, jwtExpiry(t) ?? now.addingTimeInterval(86400)) { out.append(c) }
        return out
    }

    static func jwtExpiry(_ token: String) -> Date? {
        let parts = token.split(separator: ".")
        guard parts.count >= 2, let d = unb64url(String(parts[1])),
              let j = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
              let exp = j["exp"] as? Double else { return nil }
        return Date(timeIntervalSince1970: exp)
    }
}
