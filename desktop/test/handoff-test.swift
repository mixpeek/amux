// Unit check of desktop/amux-handoff.swift: the app opens what the server
// seals (crates/amux-server/src/api/desktop_handoff.rs), and nothing else.
//   xcrun swiftc -parse-as-library -o /tmp/handoff desktop/amux-handoff.swift desktop/test/handoff-test.swift && /tmp/handoff
import CryptoKit
import Foundation

var fails = 0
func check(_ label: String, _ ok: Bool, _ detail: String = "") {
    if ok { print("  ok   \(label)") } else { print("  FAIL \(label) \(detail)"); fails += 1 }
}

@main struct HandoffTest {
    static func main() {
        // The server's vector (desktop_handoff.rs tests::VECTOR_*): app key all 1s.
        let state = "vector-state-0123456789"
        let box = "zo060cy2M-x7cMF4FKXHbs0CloUFDTRHRboFhw5YfVkDAwMDAwMDAwMDAwOADxbHAVjbjsm7nki8VEfmkEpzjGRvQ53MSkd0pkAngP5TfVyz-mYygfVCEiZx8F_2YxtMxoSWqj1cvT_BMdz0ZggW45_A8tUGTlslbZn7oImlx8ty14jVX2FdKPdsPa-S7MVDgj8q2vZEhgZpjdaEbWuF6hcRy9Mptd8MQ7A"
        let key = try! Curve25519.KeyAgreement.PrivateKey(rawRepresentation: Data(repeating: 1, count: 32))
        let cb = URL(string: "amux-handoff://done?state=\(state)&box=\(box)")!
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let h = BrowserSignin.open(callback: cb, state: state, key: key, now: now)
        check("the app opens the server's box", h == BrowserSignin.Handoff(ownerSession: "abc123", cfAuthorization: "h.p.s"), String(describing: h))

        let other = Curve25519.KeyAgreement.PrivateKey()
        check("another key cannot open it", BrowserSignin.open(callback: cb, state: state, key: other, now: now) == nil)
        check("a callback for another sign-in is refused",
              BrowserSignin.open(callback: URL(string: "amux-handoff://done?state=other-state-0123456&box=\(box)")!, state: "other-state-0123456", key: key, now: now) == nil)
        check("a callback whose state is not this sign-in's is refused", BrowserSignin.open(callback: cb, state: "vector-state-9999999999", key: key, now: now) == nil)
        check("an expired hand-off is refused", BrowserSignin.open(callback: cb, state: state, key: key, now: Date(timeIntervalSince1970: 4_102_444_801)) == nil)
        var bytes = BrowserSignin.unb64url(box)!
        bytes[bytes.count - 1] ^= 1
        let tampered = URL(string: "amux-handoff://done?state=\(state)&box=\(BrowserSignin.b64url(bytes))")!
        check("a changed byte is refused", BrowserSignin.open(callback: tampered, state: state, key: key, now: now) == nil)
        check("another scheme is refused", BrowserSignin.open(callback: URL(string: "https://done?state=\(state)&box=\(box)")!, state: state, key: key, now: now) == nil)

        // The cookies it becomes, on the server's host only.
        let jwt = "e30." + BrowserSignin.b64url(Data("{\"exp\":1800003600}".utf8)) + ".sig"
        let cs = BrowserSignin.cookies(for: URL(string: "https://amux.example.com")!, .init(ownerSession: "abc123", cfAuthorization: jwt), now: now)
        let byName = Dictionary(uniqueKeysWithValues: cs.map { ($0.name, $0) })
        check("amux's session cookie, Secure and HttpOnly, on the server's host",
              byName["__Host-amux_owner"].map { $0.value == "abc123" && $0.isSecure && $0.isHTTPOnly && $0.domain == "amux.example.com" && $0.path == "/" } == true)
        check("Access's cookie expires with its token", byName["CF_Authorization"]?.expiresDate == Date(timeIntervalSince1970: 1_800_003_600))
        check("no Access cookie when there was no Access sign-in",
              BrowserSignin.cookies(for: URL(string: "https://amux.example.com")!, .init(ownerSession: "abc123", cfAuthorization: nil), now: now).map(\.name) == ["__Host-amux_owner"])
        check("the cookie host is lowercased like the browser's",
              BrowserSignin.cookies(for: URL(string: "https://Amux.Example.com")!, .init(ownerSession: "a", cfAuthorization: nil), now: now).first?.domain == "amux.example.com")
        check("the app shows the server's code for its key (desktop_handoff.rs code())",
              BrowserSignin.code(for: key.publicKey.rawRepresentation) == "837 880")
        if fails > 0 { print("\(fails) failed"); exit(1) }
        print("all passed")
    }
}
