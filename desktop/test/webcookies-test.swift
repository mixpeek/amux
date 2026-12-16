// Unit check of desktop/amux-webcookies.swift: a native call carries the
// cookies WebKit would send to the same URL, and no others.
//   xcrun swiftc -parse-as-library -o /tmp/webcookies desktop/amux-webcookies.swift desktop/test/webcookies-test.swift && /tmp/webcookies
import Foundation

var fails = 0
func check(_ label: String, _ want: [String], _ got: [String]) {
    if want == got { print("  ok   \(label)") } else { print("  FAIL \(label): expected \(want), got \(got)"); fails += 1 }
}

func cookie(_ name: String, domain: String, path: String = "/", secure: Bool = true, expires: Date? = nil) -> HTTPCookie {
    var p: [HTTPCookiePropertyKey: Any] = [.name: name, .value: "v", .domain: domain, .path: path]
    if secure { p[.secure] = "TRUE" }
    if let e = expires { p[.expires] = e }
    return HTTPCookie(properties: p)!
}

@main struct WebCookiesTest {
    static func main() {
        let now = Date()
        let jar = [
            cookie("CF_Authorization", domain: "amux.example.com"),                 // Access, host-only
            cookie("__Host-amux_owner", domain: "amux.example.com"),                // amux's own session
            cookie("CF_Session", domain: "team.cloudflareaccess.com"),             // the login site's
            cookie("wide", domain: ".example.com"),                                 // a parent-domain cookie
            cookie("old", domain: "amux.example.com", expires: now.addingTimeInterval(-60)),
            cookie("scoped", domain: "amux.example.com", path: "/pub"),
            cookie("evil", domain: "notamux.example.com"),
        ]
        func names(_ url: String) -> [String] {
            WebCookies.matching(jar, URL(string: url)!, now: now).map(\.name).sorted()
        }
        check("an API call to the server carries Access's cookie and amux's session",
              ["CF_Authorization", "__Host-amux_owner", "wide"], names("https://amux.example.com/api/pinned"))
        check("a path cookie reaches its own path", ["CF_Authorization", "__Host-amux_owner", "scoped", "wide"],
              names("https://amux.example.com/pub/x"))
        check("and not a path that only starts with the same letters", ["CF_Authorization", "__Host-amux_owner", "wide"],
              names("https://amux.example.com/publish"))
        check("a Secure cookie never goes over plain http", [], names("http://amux.example.com/api/pinned"))
        check("another host gets none of this host's cookies", ["wide"], names("https://other.example.com/api/x"))
        check("a host-only cookie does not reach a name that merely ends the same", ["evil", "wide"],
              names("https://notamux.example.com/api/x"))
        check("the login site's cookie stays on the login site", ["CF_Session"], names("https://team.cloudflareaccess.com/x"))
        check("a host with no cookies sends none", [], names("https://127.0.0.1:8824/api/pinned"))
        // The sign-in proxy's login stays in the app (SigninSite).
        func signin(_ u: String, _ learned: Set<String> = []) -> [String] { SigninSite.matches(URL(string: u)!, learned: learned) ? ["in-app"] : ["browser"] }
        check("Cloudflare Access's login stays in the app", ["in-app"], signin("https://team.cloudflareaccess.com/cdn-cgi/access/login/x"))
        check("its OAuth callback host too", ["in-app"], signin("https://oauth-callbacks.cloudflareaccess.com/cdn-cgi/access/cb"))
        check("a look-alike host does not", ["browser"], signin("https://cloudflareaccess.com.evil.example/x"))
        check("nor the bare name", ["browser"], signin("https://notcloudflareaccess.com/x"))
        check("nor plain http", ["browser"], signin("http://team.cloudflareaccess.com/x"))
        check("another proxy's login, once learned, stays in the app", ["in-app"], signin("https://login.example.org/x", ["login.example.org"]))
        check("an ordinary site still opens in the browser", ["browser"], signin("https://github.com/x", ["login.example.org"]))
        if fails > 0 { print("\(fails) failed"); exit(1) }
        print("all passed")
    }
}
