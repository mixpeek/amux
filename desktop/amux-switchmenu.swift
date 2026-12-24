// What the Workspaces and Connection menus list (owner, 2026-12-23: "In the Mac amux menu ->
// window and right clicking the icon in dock I want to be able to change workspaces, and connect
// to different connections that are saved"). The Window menu and the Dock menu both build from
// these rows, so the two never disagree about which item is checked or why one is greyed out.
//
// A workspace is a saved layout (Config.layouts, open one = Config.activeWorkspace). A connection
// is a saved amux server address (Config.connections); the current one is the server the window
// in front shows, or the last one connected to.
//
// Pure: no window, no network. desktop/test/switchmenu-test.swift checks it.
import Foundation

struct SwitchRow: Equatable {
    let title: String
    /// What choosing it switches to: a workspace name or a connection URL.
    let value: String
    let checked: Bool
    let enabled: Bool
    let toolTip: String
}

/// scheme://host:port, lowercased, so "https://Amux.example.com/" and
/// "https://amux.example.com:443" are one server.
func switchServerKey(_ url: String) -> String? {
    guard let u = URLComponents(string: url.trimmingCharacters(in: .whitespaces)),
          let scheme = u.scheme?.lowercased(), scheme == "https" || scheme == "http",
          let host = u.host?.lowercased(), !host.isEmpty else { return nil }
    return "\(scheme)://\(host):\(u.port ?? (scheme == "https" ? 443 : 80))"
}

/// One row per saved connection. `unreachable` maps a server key to why the last probe failed;
/// such a row is disabled and says why in its title.
func connectionRows(_ connections: [(name: String, url: String)], current: String?,
                    unreachable: [String: String]) -> [SwitchRow] {
    let cur = current.flatMap(switchServerKey)
    var seen = Set<String>()
    var rows: [SwitchRow] = []
    for c in connections {
        let key = switchServerKey(c.url)
        if let k = key { if seen.contains(k) { continue }; seen.insert(k) }
        let name = c.name.isEmpty ? c.url : c.name
        let why = key.flatMap { unreachable[$0] }
        rows.append(SwitchRow(title: why.map { "\(name) (\($0))" } ?? name,
                              value: c.url,
                              checked: key != nil && key == cur,
                              enabled: key != nil && why == nil,
                              toolTip: key == nil ? "\(c.url): not an http(s) address" : c.url))
    }
    return rows
}

/// One row per saved workspace, the open one checked.
func workspaceRows(_ names: [String], active: String?) -> [SwitchRow] {
    names.map { SwitchRow(title: $0, value: $0, checked: $0 == active, enabled: true, toolTip: "") }
}

/// A short reason a probe of the server failed, from its URLError code; nil when any HTTP answer
/// came back (a 401 is still a server you can reach).
func unreachableReason(urlErrorCode: Int?, httpStatus: Int?) -> String? {
    if httpStatus != nil { return nil }
    guard let code = urlErrorCode else { return "no answer" }
    switch code {
    case NSURLErrorTimedOut: return "timed out"
    case NSURLErrorCannotFindHost, NSURLErrorDNSLookupFailed: return "host not found"
    case NSURLErrorCannotConnectToHost: return "refused"
    case NSURLErrorNotConnectedToInternet, NSURLErrorNetworkConnectionLost: return "offline"
    case NSURLErrorServerCertificateUntrusted, NSURLErrorServerCertificateHasBadDate,
         NSURLErrorServerCertificateHasUnknownRoot, NSURLErrorServerCertificateNotYetValid,
         NSURLErrorSecureConnectionFailed, NSURLErrorCancelled: return "certificate not trusted"
    default: return "unreachable"
    }
}
