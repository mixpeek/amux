// Unit check of the Workspaces and Connection menu rows (desktop/amux-switchmenu.swift), run in desktop.yml:
//   xcrun swiftc -parse-as-library -o /tmp/switchmenu desktop/amux-switchmenu.swift desktop/test/switchmenu-test.swift && /tmp/switchmenu
// The fixture is a desktop-config.json's connections and layouts as the owner's Mac saves them.
import Foundation

@main
struct SwitchMenuTest {
    static var failures = 0
    static func check(_ ok: Bool, _ what: String) {
        if ok { print("PASS \(what)") } else { print("FAIL \(what)"); failures += 1 }
    }

    static func main() {
        let fixture = """
        {"connections": [
          {"name": "localhost", "url": "https://localhost:8824"},
          {"name": "sandbox", "url": "https://sandbox.amux.io/"},
          {"name": "tailnet mini", "url": "https://mini.tail1234.ts.net:8824"},
          {"name": "dup of localhost", "url": "https://LOCALHOST:8824/"},
          {"name": "", "url": "https://box.example.com"},
          {"name": "broken", "url": "not a url"}
        ],
        "layouts": [{"name": "Morning"}, {"name": "Review"}, {"name": "Calls"}],
        "activeWorkspace": "Review"}
        """
        let obj = try! JSONSerialization.jsonObject(with: Data(fixture.utf8)) as! [String: Any]
        let conns = (obj["connections"] as! [[String: String]]).map { (name: $0["name"]!, url: $0["url"]!) }
        let names = (obj["layouts"] as! [[String: String]]).map { $0["name"]! }

        let rows = connectionRows(conns, current: "https://sandbox.amux.io:443/#board",
                                  unreachable: [switchServerKey("https://mini.tail1234.ts.net:8824")!: "timed out"])
        check(rows.map { $0.value } == ["https://localhost:8824", "https://sandbox.amux.io/", "https://mini.tail1234.ts.net:8824",
                                        "https://box.example.com", "not a url"],
              "every saved connection is listed once, in saved order (the case-different duplicate folds)")
        check(rows.filter { $0.checked }.map { $0.title } == ["sandbox"], "the current server is the one checked, port and slash aside")
        check(rows[2].title == "tailnet mini (timed out)" && !rows[2].enabled, "an unreachable connection is disabled and says why")
        check(rows[0].enabled && rows[1].enabled, "a reachable or unprobed connection can be chosen")
        check(rows[3].title == "https://box.example.com", "a connection with no name shows its address")
        check(!rows[4].enabled && !rows[4].checked, "an address that is not http(s) is listed but cannot be chosen")
        check(connectionRows(conns, current: nil, unreachable: [:]).allSatisfy { !$0.checked }, "no current server checks nothing")
        check(connectionRows([], current: "https://localhost:8824", unreachable: [:]).isEmpty, "no saved connections lists none")

        let ws = workspaceRows(names, active: obj["activeWorkspace"] as? String)
        check(ws.map { $0.title } == ["Morning", "Review", "Calls"], "every workspace is listed in saved order")
        check(ws.filter { $0.checked }.map { $0.value } == ["Review"], "the open workspace is checked")
        check(workspaceRows(names, active: nil).allSatisfy { !$0.checked }, "no open workspace checks nothing")

        check(unreachableReason(urlErrorCode: nil, httpStatus: 401) == nil, "any HTTP answer, a 401 included, is reachable")
        check(unreachableReason(urlErrorCode: NSURLErrorTimedOut, httpStatus: nil) == "timed out", "a timeout reads timed out")
        check(unreachableReason(urlErrorCode: NSURLErrorCannotConnectToHost, httpStatus: nil) == "refused", "a closed port reads refused")
        check(unreachableReason(urlErrorCode: NSURLErrorCancelled, httpStatus: nil) == "certificate not trusted",
              "a refused certificate challenge reads certificate not trusted")
        check(unreachableReason(urlErrorCode: -1, httpStatus: nil) == "unreachable", "any other failure reads unreachable")

        print(failures == 0 ? "switchmenu: all passed" : "switchmenu: \(failures) failed")
        exit(failures == 0 ? 0 : 1)
    }
}
