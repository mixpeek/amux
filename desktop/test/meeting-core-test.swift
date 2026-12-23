// The rules of desktop/amux-meeting-core.swift, against made-up calls.
//   xcrun swiftc -parse-as-library -o /tmp/m desktop/amux-meeting-core.swift desktop/test/meeting-core-test.swift && /tmp/m
import Foundation

var fails = 0
func check<T: Equatable>(_ label: String, _ got: T, _ want: T) {
    if got == want { print("  ok   \(label)") } else { print("  FAIL \(label): expected \(want), got \(got)"); fails += 1 }
}
let zoom = "us.zoom.xos", chrome = "com.google.Chrome"

/// Ticks once a second from `a` to `b`; what happened, with when.
func run(_ w: inout MeetingWatch, _ a: Int, _ b: Int, _ mic: Set<String>?, rec: String = "", paused: Bool = false, level: Double = 1) -> [String] {
    (a..<b).flatMap { t in w.tick(Double(t), onMic: mic, rec: rec, paused: paused, level: level).map { "\(t) \($0)" } }
}

@main struct T {
    static func main() {
        // Asking.
        var w = MeetingWatch(); w.mode = "ask"
        check("a call app is asked about after 3 s, once", run(&w, 0, 25, [zoom]), ["3 ask(app: \"us.zoom.xos\")"])
        check("nobody answers: the question leaves after 30 s and stays away", run(&w, 25, 400, [zoom]), ["33 withdraw"])
        _ = run(&w, 400, 402, [])
        check("the next call asks again", run(&w, 402, 410, [zoom]), ["405 ask(app: \"us.zoom.xos\")"])
        w.dismiss(410)
        _ = run(&w, 410, 420, [])
        check("not now holds for 10 minutes, through a rejoin", run(&w, 420, 1000, [zoom]), [])
        _ = run(&w, 1000, 1011, [])
        check("and then it asks", run(&w, 1011, 1020, [zoom]), ["1014 ask(app: \"us.zoom.xos\")"])
        check("never for this app", w.mute(), zoom)
        _ = run(&w, 1020, 1030, [])
        check("a muted app is never asked about", run(&w, 1030, 9000, [zoom]), [])
        w = MeetingWatch(); w.mode = "ask"
        check("a browser gets 10 s, so a voice search is no call", run(&w, 0, 9, [chrome]) + run(&w, 9, 11, []) + run(&w, 11, 25, [chrome]), ["21 ask(app: \"com.google.Chrome\")"])
        check("hanging up takes the question away", run(&w, 25, 27, []), ["25 withdraw"])
        w = MeetingWatch()
        check("off asks nothing", run(&w, 0, 100, [zoom]), [])
        w.mode = "auto"
        check("auto starts", run(&w, 100, 103, [zoom]), ["100 start(app: \"us.zoom.xos\")"])

        // Stopping.
        w = MeetingWatch()   // detection off: a recording started by hand still ends with its call
        _ = run(&w, 0, 100, [zoom], rec: "a")
        check("ten seconds away is not the end", run(&w, 100, 110, [], rec: "a") + run(&w, 110, 130, [zoom], rec: "a"), [])
        let end = run(&w, 130, 160, [], rec: "a")
        check("23 s away: a countdown from 8, then one stop", [end.first, end.last, "\(end.count)"], ["145 countdown(left: 8)", "153 stop(app: \"us.zoom.xos\")", "9"])
        w = MeetingWatch()
        _ = run(&w, 0, 100, [zoom], rec: "b")
        _ = run(&w, 100, 118, [], rec: "b")
        check("back during the countdown: it goes on", run(&w, 118, 121, [zoom], rec: "b"), ["118 keepGoing"])
        _ = run(&w, 121, 140, [], rec: "b")
        w.undo()
        check("Keep recording holds, however long", run(&w, 140, 5000, [], rec: "b"), [])
        _ = run(&w, 5000, 5010, [zoom], rec: "b")
        check("until the call comes back and ends again", run(&w, 5010, 5040, [], rec: "b").last ?? "", "5033 stop(app: \"us.zoom.xos\")")
        w = MeetingWatch()
        _ = run(&w, 0, 100, [], rec: "c")
        check("a call that came and went inside another recording stops nothing", run(&w, 100, 160, [zoom], rec: "c") + run(&w, 160, 400, [], rec: "c"), [])
        w = MeetingWatch()
        _ = run(&w, 0, 100, nil, rec: "d")
        check("macOS cannot name the app: never stop", run(&w, 100, 900, nil, rec: "d"), [])
        w = MeetingWatch()
        _ = run(&w, 0, 100, [zoom], rec: "e")
        check("macOS stops answering mid-call: never stop", run(&w, 100, 900, nil, rec: "e"), [])
        w = MeetingWatch()
        _ = run(&w, 0, 100, [zoom], rec: "f")
        check("a paused recording is left alone", run(&w, 100, 400, [], rec: "f", paused: true), [])
        w = MeetingWatch(); w.autoStop = false
        _ = run(&w, 0, 100, [zoom], rec: "g")
        check("switched off, nothing stops", run(&w, 100, 400, [], rec: "g"), [])
        w = MeetingWatch()
        _ = run(&w, 0, 100, [zoom, chrome], rec: "h")
        check("two calls: the end of one is not the end", run(&w, 100, 300, [chrome], rec: "h"), [])

        // Silence.
        w = MeetingWatch()
        check("nine quiet minutes say nothing", run(&w, 0, 540, [zoom], rec: "q", level: 0), [])
        check("fifteen ask, and never stop", run(&w, 540, 1500, [zoom], rec: "q", level: 0), ["900 quiet(minutes: 15)"])
        _ = run(&w, 1500, 1501, [zoom], rec: "q", level: 0.2)
        check("a voice starts the count again", run(&w, 1501, 2400, [zoom], rec: "q", level: 0), [])

        // Names and windows.
        let known: Set<String> = [zoom, chrome, "com.microsoft.teams"]
        check("a browser's helper is the browser", MeetingWatch.app("com.google.Chrome.helper", known), chrome)
        check("another app is not a call", MeetingWatch.app("com.apple.VoiceMemos", known), nil)
        func win(_ id: UInt32, _ b: String, _ t: String, _ x: Int = 1200, _ y: Int = 800) -> MeetingWindow { MeetingWindow(id: id, bundle: b, app: b, title: t, w: x, h: y) }
        let z1 = win(1, zoom, "Zoom Meeting"), z2 = win(2, zoom, "Zoom Workplace"), bar = win(3, zoom, "", 300, 60)
        let mail = win(4, "com.apple.mail", "Inbox"), c1 = win(5, chrome, "Meet - abc-defg-hij"), c2 = win(6, chrome, "Salaries - Google Sheets", 1600, 1000)
        check("Zoom's meeting window, not its lobby or toolbar", meetingWindows(zoom, [bar, z2, z1, mail]).pick, z1)
        check("the tab that is the call", meetingWindows(chrome, [c2, c1, mail]).pick, c1)
        check("a browser with no call in a title is asked about, never guessed", meetingWindows(chrome, [c2, mail]).pick, nil)
        check("and offers only that browser", meetingWindows(chrome, [c2, mail]).offer, [c2])
        check("two meeting windows: ask, both offered", meetingWindows(zoom, [z1, win(7, zoom, "Zoom Meeting 2", 900, 600)]).offer.map { $0.id }, [1, 7])
        check("Safari's call cannot be told apart: ask", meetingWindows("com.apple.WebKit.GPU", [win(8, "com.apple.Safari", "Google Meet")]).pick, nil)
        check("no window of the app: offer everything", meetingWindows(zoom, [mail]).offer, [mail])
        print(fails == 0 ? "PASS" : "FAIL (\(fails))")
        exit(fails == 0 ? 0 : 1)
    }
}
