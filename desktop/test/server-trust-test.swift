// Unit check of serverTrustVerdict / isLocalHost (scripts/amux-menubar.swift), run in desktop.yml:
//   xcrun swiftc -parse-as-library -D AMUX_APP -o /tmp/servertrust scripts/amux-menubar.swift desktop/test/server-trust-test.swift -framework Cocoa -framework WebKit && /tmp/servertrust
// Native calls carry the owner's token: any certificate is accepted only from a
// local host, and a public host must pass the system's validation.
import Foundation

@main
struct ServerTrustTest {
    static var failures = 0
    static func check(_ ok: Bool, _ what: String) {
        if ok { print("PASS \(what)") } else { print("FAIL \(what)"); failures += 1 }
    }

    static func main() {
        let local = ["localhost", "LOCALHOST", "127.0.0.1", "::1", "[::1]", "mac.local",
                     "10.0.0.5", "192.168.1.20", "172.16.0.1", "172.31.255.255"]
        for h in local {
            check(serverTrustVerdict(host: h) { false } == .acceptAnyCertificate, "local \(h): a self-signed certificate is accepted")
        }
        let publicHosts = ["amux.javanpoirier.com", "Amux.javanpoirier.com", "example.com",
                           "10.evil.com", "192.168.evil.com", "172.16.evil.com", "127.0.0.1.evil.com",
                           "172.15.0.1", "172.32.0.1", "8.8.8.8", "100.64.0.1", "10.0.0", "10.0.0.256", "evil.local.com"]
        for h in publicHosts {
            check(serverTrustVerdict(host: h) { false } == .refused, "public \(h): an untrusted certificate is refused")
            check(serverTrustVerdict(host: h) { true } == .systemValidated, "public \(h): a system-trusted certificate passes")
        }
        var asked = false
        _ = serverTrustVerdict(host: "localhost") { asked = true; return false }
        check(!asked, "a local host never needs the system's validation")
        print(failures == 0 ? "server-trust: all passed" : "server-trust: \(failures) failed")
        exit(failures == 0 ? 0 : 1)
    }
}
