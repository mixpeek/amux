// When to ask about a call, when to stop with it, and which window is the
// call (MSG-160399). Rules only, no windows and no recorder: AppDelegate
// (amux-recorder.swift) feeds MeetingWatch what macOS says and does what it
// answers, and desktop/test/meeting-core-test.swift feeds it made-up calls.
//
// The rule that shapes it: a recording is never stopped on a guess. It stops
// by itself only when macOS named the call's app on the microphone when the
// recording began (macOS 14.2 and later) and then says that app left. A long
// silence is a guess, so silence only asks.

import Foundation

struct MeetingRules {
    /// A calling app is on the microphone this long before amux asks. Browsers
    /// and Slack use it for short things too (a search, a voice clip).
    static let askAfter: Double = 3, askAfterShared: Double = 10
    static let askFor: Double = 30             // the question's time on screen
    static let askAgain: Double = 120          // same app, after a question nobody answered
    static let dismissedFor: Double = 600      // after "not now"
    static let leftFor: Double = 15            // the app is off the microphone before the countdown
    static let countdown: Double = 8
    static let settle: Double = 10             // apps seen this soon after the start are the recording's call
    static let quietFor: Double = 15 * 60
    static let quietLevel: Double = 0.003
}

enum MeetingAct: Equatable {
    case ask(app: String), withdraw, start(app: String)
    case countdown(left: Int), keepGoing, stop(app: String)
    case quiet(minutes: Int)
}

struct MeetingWatch {
    var mode = "off"                // off, ask, auto
    var autoStop = true
    var muted: Set<String> = []

    private var since: [String: Double] = [:]
    private var answered: Set<String> = []      // asked, recorded or dismissed: once per call
    private var restUntil: [String: Double] = [:]
    private(set) var asking: (app: String, at: Double)?

    private var recording = ""
    private var startedAt = 0.0
    private(set) var call: Set<String> = []     // on the microphone when the recording began
    private(set) var leftAt: Double?
    private(set) var countingFrom: Double?
    private var held = false                    // "keep recording", until the app is back
    private var quietSince: Double?

    /// The app is a call. Helpers count as their app: a browser captures in one.
    static func app(_ bundle: String, _ known: Set<String>) -> String? {
        let id = bundle.lowercased()
        if id == "com.apple.webkit.gpu" { return "com.apple.WebKit.GPU" }
        return known.first { id == $0.lowercased() || id.hasPrefix($0.lowercased() + ".") }
    }
    static let quick: Set<String> = ["us.zoom.xos", "com.microsoft.teams", "com.microsoft.teams2", "com.apple.FaceTime",
                                     "com.cisco.webexmeetingsapp", "com.cisco.webex.meetings", "com.hnc.Discord"]

    /// `onMic`: the calling apps on the microphone now; nil when macOS cannot
    /// say. `rec`: the running recording's id, "" when none.
    mutating func tick(_ now: Double, onMic: Set<String>?, rec: String, paused: Bool = false, level: Double = 1) -> [MeetingAct] {
        for a in since.keys where !(onMic ?? []).contains(a) { since[a] = nil; answered.remove(a) }
        for a in onMic ?? [] where since[a] == nil { since[a] = now }
        guard rec.isEmpty else { return running(now, onMic, rec, paused, level) }
        if !recording.isEmpty { recording = ""; call = []; leftAt = nil; countingFrom = nil; held = false; quietSince = nil }

        var out: [MeetingAct] = []
        if let q = asking {
            if since[q.app] == nil || mode == "off" { asking = nil; out.append(.withdraw) }
            else if now - q.at >= MeetingRules.askFor { asking = nil; restUntil[q.app] = now + MeetingRules.askAgain; out.append(.withdraw) }
        }
        guard mode != "off", asking == nil else { return out }
        for (a, t) in since.sorted(by: { $0.value < $1.value })
        where !answered.contains(a) && !muted.contains(a) && now >= (restUntil[a] ?? 0)
            && now - t >= (Self.quick.contains(a) ? MeetingRules.askAfter : MeetingRules.askAfterShared) {
            answered.insert(a)
            if mode == "auto" { out.append(.start(app: a)) } else { asking = (a, now); out.append(.ask(app: a)) }
            break
        }
        return out
    }

    private mutating func running(_ now: Double, _ onMic: Set<String>?, _ rec: String, _ paused: Bool, _ level: Double) -> [MeetingAct] {
        var out: [MeetingAct] = []
        if rec != recording {
            recording = rec; startedAt = now; call = []; leftAt = nil; countingFrom = nil; held = false; quietSince = nil
            if asking != nil { asking = nil; out.append(.withdraw) }
        }
        answered.formUnion(since.keys)      // no question about this call once it ends
        if now - startedAt <= MeetingRules.settle { call.formUnion(onMic ?? []) }

        if paused || level >= MeetingRules.quietLevel { quietSince = nil }
        else if let q = quietSince {
            if now - q >= MeetingRules.quietFor { quietSince = now; out.append(.quiet(minutes: Int(MeetingRules.quietFor / 60))) }
        } else { quietSince = now }

        let still = onMic.map { !$0.isDisjoint(with: call) } ?? true   // macOS did not say: not over
        guard autoStop, !call.isEmpty, !paused, !still else {
            if still { held = false }
            leftAt = nil
            if countingFrom != nil { countingFrom = nil; out.append(.keepGoing) }
            return out
        }
        guard !held else { return out }
        leftAt = leftAt ?? now
        if let c = countingFrom {
            let left = MeetingRules.countdown - (now - c)
            if left <= 0 {
                countingFrom = nil; held = true      // once, whatever the recorder does next
                out.append(.stop(app: call.sorted().first ?? ""))
            } else { out.append(.countdown(left: Int(left.rounded(.up)))) }
        } else if now - leftAt! >= MeetingRules.leftFor {
            countingFrom = now
            out.append(.countdown(left: Int(MeetingRules.countdown)))
        }
        return out
    }

    /// The end of a call is being timed, so ticks should come every second.
    var close: Bool { leftAt != nil || countingFrom != nil }

    mutating func dismiss(_ now: Double) { if let q = asking { restUntil[q.app] = now + MeetingRules.dismissedFor; asking = nil } }
    mutating func mute() -> String? { defer { asking = nil }; if let q = asking { muted.insert(q.app); return q.app }; return nil }
    /// "Keep recording": this recording runs on until the call's app is back.
    mutating func undo() { countingFrom = nil; leftAt = nil; held = true }
}

struct MeetingWindow: Equatable { var id: UInt32; var bundle: String; var app: String; var title: String; var w: Int; var h: Int }

/// The call's window: one when there is no doubt, else what to offer, the
/// likeliest first. A browser's other windows are never taken for the call.
func meetingWindows(_ app: String?, _ all: [MeetingWindow]) -> (pick: MeetingWindow?, offer: [MeetingWindow]) {
    let browsers: Set<String> = ["com.google.Chrome", "com.apple.Safari", "company.thebrowser.Browser", "org.mozilla.firefox", "com.microsoft.edgemac", "com.brave.Browser"]
    let webkit = app == "com.apple.WebKit.GPU"
    let fits = { (w: MeetingWindow) in w.w >= 320 && w.h >= 200 }
    let named = { (w: MeetingWindow) -> Bool in
        let t = w.title.lowercased()
        return ["meet - ", "meet – ", "google meet", "zoom meeting", "zoom webinar", "huddle", "webex", "microsoft teams meeting", "| microsoft teams", "facetime"].contains { t.contains($0) }
    }
    let rank = { (a: MeetingWindow, b: MeetingWindow) in named(a) != named(b) ? named(a) : a.w * a.h > b.w * b.h }
    let own = all.filter { fits($0) && (webkit ? browsers.contains($0.bundle) : $0.bundle == app) }.sorted(by: rank)
    guard !own.isEmpty else { return (nil, all.filter(fits).sorted(by: rank)) }
    let clear = own.filter(named)
    if clear.count == 1, !webkit { return (clear[0], own) }
    if own.count == 1, !webkit, !browsers.contains(app ?? "") { return (own[0], own) }
    return (nil, own)
}
