import Foundation

/// The server address as a person types it, made into one the app can open.
/// "my-mac.local:8824" and "amux.tail-1234.ts.net:8824/ " are how an address is read
/// aloud, copied from Tailscale or typed on a phone; the form used to refuse both and ask
/// for "https://".
enum ServerAddress {
    static func normalize(_ typed: String) -> String? {
        var s = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !s.isEmpty, s.rangeOfCharacter(from: .whitespacesAndNewlines) == nil else { return nil }
        if !s.contains("://") { s = "https://" + s }
        guard var c = URLComponents(string: s), let scheme = c.scheme?.lowercased(),
              scheme == "https" || scheme == "http", let host = c.host, !host.isEmpty else { return nil }
        c.scheme = scheme
        c.host = host.lowercased()
        while c.path.hasSuffix("/") { c.path.removeLast() }
        return c.string
    }
}
