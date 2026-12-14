import Foundation
import Security

/// The sign-in of a server that sits behind the amux door (sandbox.amux.io and
/// every amux Cloud host, `cloud/desktop/door.py`).
///
/// The door answers every request that has no `amux_door` cookie and no Basic
/// credentials with `401 {"error":"sign in required"}`, before amux ever sees
/// it. The app signs in inside its web view, so WebKit holds those cookies; the
/// share extension is another process with an ephemeral URLSession and has
/// none. So on a door host the share sheet's first call, the worker list,
/// failed with "amux returned 401: {"error":"sign in required"}" while the app
/// itself worked (Doron, 2026-12-14, sharing from X).
///
/// The app copies the door's cookies here whenever its dashboard loads, and
/// AmuxClient puts them on its requests. They go in the keychain, under the App
/// Group as the access group, so only this app's targets can read them and only
/// on this device. Nothing else is stored: the door cookie is the same session
/// the app's web view already holds, and it expires the same way.
enum DoorSession {

    /// `amux_door`, `amux_door_device`, `amux_door_vm`, `amux_door_view`.
    static let cookiePrefix = "amux_door"

    private static let service = "io.amux.door-session"

    /// `name=value` pairs worth carrying to `host`: the door's own cookies,
    /// unexpired, set for that host or a parent domain of it.
    static func pairs(from cookies: [HTTPCookie], host: String, now: Date = Date()) -> [String: String] {
        let h = host.lowercased()
        var out: [String: String] = [:]
        for c in cookies where c.name.hasPrefix(cookiePrefix)
            && domainMatches(c.domain, host: h)
            && (c.expiresDate.map { $0 > now } ?? true) {
            out[c.name] = c.value
        }
        return out
    }

    static func domainMatches(_ domain: String, host: String) -> Bool {
        var d = domain.lowercased()
        if d.hasPrefix(".") { d.removeFirst() }
        return !d.isEmpty && (host == d || host.hasSuffix("." + d))
    }

    /// The cookies to send to `server`, rebuilt for its host. Empty when the app
    /// has not signed in there (or the server has no door).
    static func cookies(for server: URL) -> [HTTPCookie] {
        guard let host = server.host?.lowercased(), let stored = load(host: host) else { return [] }
        return stored.sorted { $0.key < $1.key }.compactMap { name, value in
            HTTPCookie(properties: [.name: name, .value: value, .domain: host,
                                    .path: "/", .secure: "TRUE"])
        }
    }

    // MARK: - Keychain

    private static func query(_ host: String) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: service,
         kSecAttrAccount as String: host,
         kSecAttrAccessGroup as String: AmuxStore.appGroupID]
    }

    /// Replace what is kept for `host`; an empty set deletes it, so signing out
    /// in the app signs the share sheet out too. Returns the keychain status.
    @discardableResult
    static func save(_ pairs: [String: String], host: String) -> OSStatus {
        let h = host.lowercased()
        SecItemDelete(query(h) as CFDictionary)
        guard !pairs.isEmpty, let data = try? JSONEncoder().encode(pairs) else { return errSecSuccess }
        var add = query(h)
        add[kSecValueData as String] = data
        add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        return SecItemAdd(add as CFDictionary, nil)
    }

    static func load(host: String) -> [String: String]? {
        var q = query(host.lowercased())
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess,
              let data = out as? Data,
              let pairs = try? JSONDecoder().decode([String: String].self, from: data),
              !pairs.isEmpty else { return nil }
        return pairs
    }
}
