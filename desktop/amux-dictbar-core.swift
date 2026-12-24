import Foundation
import CoreGraphics

// What the dictation bar decides, apart from how it draws: where it sits, what
// your dictionary does to the words, and which words an edit teaches.
// Pure: no window, no event. desktop/test/dictbar-core-test.swift checks it.

enum DictBarPlace: String { case bottom, left, right, free }

/// Where the bar sits, per display (owner, 2026-12-17: it "can be dragged
/// anywhere and remembers its place"). It used to have three places, as
/// Athena's has, and one answer for every display. Now letting go on a dock
/// zone docks it and letting go anywhere else leaves it there. A free place is
/// kept as a fraction of the display's usable area, so it holds through a
/// resolution change, and a display with no place of its own uses the last one
/// chosen.
struct DictBarSpots: Codable, Equatable {
    struct Spot: Codable, Equatable {
        var place: String
        var x = 0.5, y = 0.5      // the pill's centre, 0 to 1 from the lower left
        var dock: DictBarPlace { DictBarPlace(rawValue: place) ?? .bottom }
    }
    var displays: [String: Spot] = [:]
    var last = Spot(place: DictBarPlace.bottom.rawValue)
    /// The display the bar was put on by hand; "" until it has been.
    var home = ""

    func spot(on display: String) -> Spot { displays[display] ?? last }

    mutating func put(_ place: DictBarPlace, centre c: CGPoint, in area: CGRect, display: String) {
        func share(_ v: CGFloat, _ from: CGFloat, _ size: CGFloat) -> Double { size > 0 ? Double(min(1, max(0, (v - from) / size))) : 0.5 }
        let s = Spot(place: place.rawValue, x: share(c.x, area.minX, area.width), y: share(c.y, area.minY, area.height))
        displays[display] = s
        last = s
        home = display
    }

    /// The display to show the bar on. Its own when that is connected;
    /// otherwise the one given, and its own is kept for when it returns.
    func display(of connected: [String], fallback: String) -> String { connected.contains(home) ? home : fallback }
}

/// A pill centred at `spot` in `area`, with its label above it (below, when
/// there is no room above), all of it on screen. `pill` and `label` come back
/// relative to `frame`.
func dictBarFreeLayout(spot: DictBarSpots.Spot, pill p: CGSize, label l: CGSize, in area: CGRect, gap: CGFloat = 6)
    -> (frame: CGRect, pill: CGRect, label: CGRect) {
    func clamp(_ v: CGFloat, _ lo: CGFloat, _ hi: CGFloat) -> CGFloat { max(lo, min(v, max(lo, hi))) }
    // With a message showing there is no pill; the message takes its place.
    let anchor = p == .zero ? l : p
    let x = clamp(area.minX + spot.x * area.width - anchor.width / 2, area.minX, area.maxX - anchor.width)
    let y = clamp(area.minY + spot.y * area.height - anchor.height / 2, area.minY, area.maxY - anchor.height)
    let main = CGRect(x: x.rounded(), y: y.rounded(), width: anchor.width, height: anchor.height)
    guard p != .zero else { return (main, .zero, CGRect(origin: .zero, size: l)) }
    guard l != .zero else { return (main, CGRect(origin: .zero, size: p), .zero) }
    let above = main.maxY + gap + l.height <= area.maxY
    let lab = CGRect(x: clamp(main.midX - l.width / 2, area.minX, area.maxX - l.width).rounded(),
                     y: above ? main.maxY + gap : main.minY - gap - l.height, width: l.width, height: l.height)
    let f = main.union(lab)
    return (f, main.offsetBy(dx: -f.minX, dy: -f.minY), lab.offsetBy(dx: -f.minX, dy: -f.minY))
}

// ── The three buttons under the pointer (owner, 2026-12-24: Athena's Dictate and
// Start Notetaker, "but add another": Record Screen) ──

enum DictBarButton: String, CaseIterable { case notes, dictate, screen }

/// Each button in a pill whose lower left is (0, 0). Dictate is in the middle,
/// where the resting pill was: a click that lands before the buttons are seen
/// dictates, as it always did, and never starts a recording.
func dictBarButtons(vertical: Bool) -> (size: CGSize, rects: [(button: DictBarButton, rect: CGRect)]) {
    let round: CGFloat = 30, long: CGFloat = 49, gap: CGFloat = 3
    let total = round + gap + long + gap + round
    var at: CGFloat = 0
    let rects = DictBarButton.allCases.map { b -> (button: DictBarButton, rect: CGRect) in
        let n = b == .dictate ? long : round
        defer { at += n + gap }
        // Upright, the first is at the top (y grows upwards).
        return (b, vertical ? CGRect(x: 0, y: total - at - n, width: round, height: n) : CGRect(x: at, y: 0, width: n, height: round))
    }
    return (vertical ? CGSize(width: round, height: total) : CGSize(width: total, height: round), rects)
}

/// What the recording buttons say and do now. One meeting is one recording:
/// Record Screen adds the picture to a recording that runs, and stopping it
/// takes only the picture away unless the recording began with the screen.
struct DictBarRecording: Equatable {
    enum Act: String { case startNotes, startScreen, addScreen, dropScreen, stop, stopScreenOnly }
    var notes: (label: String, act: Act, on: Bool)
    var screen: (label: String, act: Act, on: Bool)

    /// `active`: the recorder runs. `filming`: with a picture. `screenLed`: it
    /// began as Record Screen. `screenOnly`: the Record tab's older screen recorder runs.
    init(active: Bool, filming: Bool, screenLed: Bool, screenOnly: Bool) {
        if active && screenLed {
            notes = ("Stop Recording", .stop, true)
        } else {
            notes = active ? ("Stop Notetaker", .stop, true) : ("Start Notetaker", .startNotes, false)
        }
        if screenOnly { screen = ("Stop Recording", .stopScreenOnly, true) }
        else if active && screenLed { screen = ("Stop Recording", .stop, true) }
        else if active && filming { screen = ("Stop Filming", .dropScreen, true) }
        else if active { screen = ("Add Screen", .addScreen, false) }
        else { screen = ("Record Screen", .startScreen, false) }
    }
    var any: Bool { notes.on || screen.on }
    static func == (a: Self, b: Self) -> Bool { a.notes == b.notes && a.screen == b.screen }
}

// ── The dictionary ──

struct DictRow: Equatable { var heard: String; var written: String }

/// The dictionary overrides the transcript: a phrase it lists is written the
/// way it says. The same rule as the server's (dictation.rs correct_words), run
/// here because the bar pastes before the server has seen the take; until
/// 2026-12-17 the words went in without it and only the history was corrected.
/// Both run desktop/test/fixtures/dictionary-override.json.
func dictApply(_ text: String, _ rows: [DictRow]) -> String {
    let t = Array(text)
    func isWord(_ c: Character) -> Bool { c.isLetter || c.isNumber || c == "_" }
    let list: [(heard: [Character], written: String)] = rows.compactMap { r in
        let h = r.heard.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        let w = r.written.trimmingCharacters(in: .whitespacesAndNewlines)
        return h.isEmpty ? nil : (Array(h), w.isEmpty ? h : w)
    }.enumerated().sorted { $0.element.heard.count != $1.element.heard.count ? $0.element.heard.count > $1.element.heard.count : $0.offset < $1.offset }
        .map(\.element)
    func match(_ at: Int, _ phrase: [Character]) -> Int? {
        var i = at
        for p in phrase {
            if p == " " {
                let from = i
                while i < t.count, t[i].isWhitespace { i += 1 }
                if i == from { return nil }
            } else {
                guard i < t.count, t[i].lowercased() == p.lowercased() else { return nil }
                i += 1
            }
        }
        return i
    }
    var out = "", i = 0
    scan: while i < t.count {
        if i == 0 || !isWord(t[i - 1]) || !isWord(t[i]) {
            for r in list {
                guard let end = match(i, r.heard), end >= t.count || !isWord(t[end]) || !isWord(t[end - 1]) else { continue }
                out += r.written
                i = end
                continue scan
            }
        }
        out.append(t[i])
        i += 1
    }
    return out
}

// ── What an edit teaches ──

func dictWordKey(_ w: Substring) -> String {
    var s = String(w)
    let lead = CharacterSet(charactersIn: " \"'([{"), trail = CharacterSet(charactersIn: " \"'.,;:!?)]}")
    while let c = s.unicodeScalars.first, lead.contains(c) { s.removeFirst() }
    while let c = s.unicodeScalars.last, trail.contains(c) { s.removeLast() }
    return s
}

/// Every run of 1 to 3 dictated words an edit replaced with 1 to 3 others, as
/// app.js _dictRegions: words are aligned first, so fixing a name AND adding a
/// sentence still teaches the name.
func dictRegions(dictated: String, before: String, after: String) -> [(String, String)] {
    let a = before.split(whereSeparator: { $0.isWhitespace }), b = after.split(whereSeparator: { $0.isWhitespace })
    let n = a.count, m = b.count
    guard n > 0, m > 0, n * m <= 250_000 else { return [] }
    var same = Array(repeating: Array(repeating: 0, count: m + 1), count: n + 1)
    for i in stride(from: n - 1, through: 0, by: -1) {
        for j in stride(from: m - 1, through: 0, by: -1) {
            same[i][j] = a[i] == b[j] ? same[i + 1][j + 1] + 1 : max(same[i + 1][j], same[i][j + 1])
        }
    }
    let heard = Set(dictated.split(whereSeparator: { $0.isWhitespace }).map { dictWordKey($0).lowercased() })
    var out: [(String, String)] = [], seen = Set<String>(), i = 0, j = 0
    while i < n || j < m {
        if i < n, j < m, a[i] == b[j] { i += 1; j += 1; continue }
        let si = i, sj = j
        while (i < n || j < m) && !(i < n && j < m && a[i] == b[j]) {
            if j >= m || (i < n && same[i + 1][j] >= same[i][j + 1]) { i += 1 } else { j += 1 }
        }
        let from = a[si..<i].map(dictWordKey).filter { !$0.isEmpty }, to = b[sj..<j].map(dictWordKey).filter { !$0.isEmpty }
        if from.isEmpty || to.isEmpty || from.count > 3 || to.count > 3 { continue }
        // Replacing everything is new text, not a fixed word.
        if si == 0 && i == n && n > 1 { continue }
        if !from.allSatisfy({ heard.contains($0.lowercased()) }) { continue }
        let f = from.joined(separator: " "), t = to.joined(separator: " ")
        if f != t, seen.insert(f.lowercased() + ">" + t.lowercased()).inserted { out.append((f, t)) }
    }
    return out
}

/// The words an edit replaced in dictated text, as app.js _dictCorrections.
func dictCorrections(dictated: String, before: String, after: String) -> [(String, String)] {
    let all = dictRegions(dictated: dictated, before: before, after: after)
    return all.isEmpty ? dictCorrectionOne(dictated: dictated, before: before, after: after) : all
}

/// One replaced run found from the two ends, for the edits the alignment
/// misses, as app.js _dictCorrectionOne.
private func dictCorrectionOne(dictated: String, before: String, after: String) -> [(String, String)] {
    let a = before.split(whereSeparator: { $0.isWhitespace }), b = after.split(whereSeparator: { $0.isWhitespace })
    var i = 0
    while i < a.count && i < b.count && a[i] == b[i] { i += 1 }
    var ja = a.count, jb = b.count
    while ja > i && jb > i && a[ja - 1] == b[jb - 1] { ja -= 1; jb -= 1 }
    let from = a[i..<ja].map(dictWordKey).filter { !$0.isEmpty }, to = b[i..<jb].map(dictWordKey).filter { !$0.isEmpty }
    if from.isEmpty || to.isEmpty || from.count > 3 || to.count > 3 { return [] }
    if i == 0 && ja == a.count && a.count > 1 { return [] }
    let heard = Set(dictated.split(whereSeparator: { $0.isWhitespace }).map { dictWordKey($0).lowercased() })
    if !from.allSatisfy({ heard.contains($0.lowercased()) }) { return [] }
    let f = from.joined(separator: " "), t = to.joined(separator: " ")
    return f == t ? [] : [(f, t)]
}

/// 0 to 1: how alike two texts are (letters and digits, any case), as app.js _dictLikeness.
func dictLikeness(_ a: String, _ b: String) -> Double {
    func norm(_ s: String) -> [Character] { Array(s.lowercased().filter { $0.isLetter || $0.isNumber }) }
    let x = norm(a), y = norm(b)
    guard !x.isEmpty, !y.isEmpty else { return 0 }
    if x == y { return 1 }
    var prev = Array(0...y.count)
    for i in 1...x.count {
        var cur = [i] + Array(repeating: 0, count: y.count)
        for j in 1...y.count { cur[j] = min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (x[i - 1] == y[j - 1] ? 0 : 1)) }
        prev = cur
    }
    return 1 - Double(prev[y.count]) / Double(max(x.count, y.count))
}

/// Wispr Flow's rewrite guard, as app.js _dictRewritten.
func dictRewritten(before: String, now: String) -> Bool {
    if before.count > 4000 || now.count > 4000 { return false }
    return 1 - dictLikeness(before, now) > 0.2 + 0.4 / (1 + Double(before.count) / 30)
}

/// Whether heard -> typed teaches the dictionary, as app.js _dictTaught.
func dictTaught(from: String, to: String) -> Bool {
    let t = to.trimmingCharacters(in: .whitespaces)
    if t.isEmpty || t == from.trimmingCharacters(in: .whitespaces) { return false }
    // A possessive is never learned, added or taken off (as app.js _dictTaught).
    func poss(_ x: String) -> String {
        var y = x.trimmingCharacters(in: .whitespaces)
        for suf in ["'s", "\u{2019}s", "'S", "\u{2019}S"] where y.hasSuffix(suf) { y.removeLast(2) }
        return y
    }
    if t.hasSuffix("'s") || t.hasSuffix("\u{2019}s") || poss(t) == poss(from) { return false }
    // A number edit ("90%" to "95%") is a change of mind, not a mishearing (TypeWhisper refuses them).
    let digit = CharacterSet.decimalDigits
    if t.rangeOfCharacter(from: digit) != nil,
       from.rangeOfCharacter(from: digit) != nil || t.unicodeScalars.allSatisfy({ digit.contains($0) || " .,%$:+-".unicodeScalars.contains($0) }) { return false }
    if dictLikeness(from, t) < 0.4 { return false }
    return t.rangeOfCharacter(from: CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789&+#@._-")) != nil
        || t.filter { !$0.isWhitespace }.count >= 6
}

// ── The key you hold, and the shortcut that starts and stops a take ──
// (Athena research, item 7: hold fn, Right ⌥ or Right ⌘; a toggle chord you
// choose, checked against the shortcuts macOS and amux already use.)

enum DictHoldKey: String, CaseIterable {
    case fn, rightOption = "right-option", rightCommand = "right-command"
    var keyCode: UInt16 { switch self { case .fn: 63; case .rightOption: 61; case .rightCommand: 54 } }
    /// The bit in an event's modifier flags that is set while this very key is
    /// down (NSEvent .function; NX_DEVICERALTKEYMASK; NX_DEVICERCMDKEYMASK).
    var mask: UInt { switch self { case .fn: 0x800000; case .rightOption: 0x40; case .rightCommand: 0x10 } }
    var label: String { switch self { case .fn: "fn (🌐)"; case .rightOption: "Right Option (⌥)"; case .rightCommand: "Right Command (⌘)" } }
    var short: String { switch self { case .fn: "fn"; case .rightOption: "right ⌥"; case .rightCommand: "right ⌘" } }
    /// Whether a flagsChanged event says this key is down. nil: the event is another key's.
    func isDown(keyCode k: UInt16, flags: UInt) -> Bool? { k == keyCode ? flags & mask != 0 : nil }
}

/// What this Mac's dictation in any app is set to (Settings > This Mac).
/// Kept beside the app's config, so a test copy has its own.
struct DictMacPrefs: Codable, Equatable {
    var holdKey = DictHoldKey.fn.rawValue
    var toggleChord = ""          // DictChord.text, "" for none
    var muteOutput = false        // mute other sound while a take runs
    /// A double tap of the hold key starts a hands-free take; a tap ends it.
    /// Optional so a prefs file written before it still decodes (a missing key
    /// fails the whole decode and would reset every setting). nil reads as on,
    /// the Hotkeys default ("Globe Globe", hk-dictate-globe).
    var doubleTap: Bool? = nil
    var hold: DictHoldKey { DictHoldKey(rawValue: holdKey) ?? .fn }
    var doubleTapOn: Bool { doubleTap ?? true }
    /// "press enter" said last presses Return after the words are in. Off until
    /// asked for: Return sends a message. Optional for the reason above.
    var pressEnter: Bool? = nil
    var pressEnterOn: Bool { pressEnter ?? false }
}

/// Two quick taps of the hold key: the second tap says so. A tap is a press
/// of at most `maxPress` s; the second must start within `within` s of the
/// first ending (the page's "Globe Globe" uses 0.45 s too). A long press, or a
/// third tap, starts the count again.
struct DictDoubleTap {
    var within: TimeInterval = 0.45
    var maxPress: TimeInterval = 0.35
    private var lastTapEnd: TimeInterval?
    init(within: TimeInterval = 0.45, maxPress: TimeInterval = 0.35) { self.within = within; self.maxPress = maxPress }
    mutating func tap(pressed: TimeInterval, released: TimeInterval) -> Bool {
        guard released - pressed <= maxPress else { lastTapEnd = nil; return false }
        if let last = lastTapEnd, pressed - last <= within { lastTapEnd = nil; return true }
        lastTapEnd = released
        return false
    }
    mutating func reset() { lastTapEnd = nil }
}

/// A shortcut such as "ctrl+opt+Space": modifiers, then a key named as the
/// page's KeyboardEvent.code names it, so Settings can record one as typed.
struct DictChord: Equatable {
    var code: String
    var cmd = false, ctrl = false, opt = false, shift = false

    static let keyCodes: [String: Int] = {
        var m: [String: Int] = ["Space": 0x31, "Tab": 0x30, "Enter": 0x24, "Backquote": 0x32, "Minus": 0x1B, "Equal": 0x18,
                                "BracketLeft": 0x21, "BracketRight": 0x1E, "Backslash": 0x2A, "Semicolon": 0x29, "Quote": 0x27,
                                "Comma": 0x2B, "Period": 0x2F, "Slash": 0x2C,
                                "ArrowLeft": 0x7B, "ArrowRight": 0x7C, "ArrowDown": 0x7D, "ArrowUp": 0x7E]
        let letters: [Character: Int] = ["A": 0x00, "S": 0x01, "D": 0x02, "F": 0x03, "H": 0x04, "G": 0x05, "Z": 0x06, "X": 0x07,
                                         "C": 0x08, "V": 0x09, "B": 0x0B, "Q": 0x0C, "W": 0x0D, "E": 0x0E, "R": 0x0F, "Y": 0x10,
                                         "T": 0x11, "O": 0x1F, "U": 0x20, "I": 0x22, "P": 0x23, "L": 0x25, "J": 0x26, "K": 0x28,
                                         "N": 0x2D, "M": 0x2E]
        for (c, v) in letters { m["Key\(c)"] = v }
        for (d, v) in zip("0123456789", [0x1D, 0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19]) { m["Digit\(d)"] = v }
        for (i, v) in [0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F].enumerated() { m["F\(i + 1)"] = v }
        return m
    }()

    init(code: String, cmd: Bool = false, ctrl: Bool = false, opt: Bool = false, shift: Bool = false) {
        self.code = code; self.cmd = cmd; self.ctrl = ctrl; self.opt = opt; self.shift = shift
    }

    /// nil for text that names no key, or a plain key with no ⌘, ⌃ or ⌥ (it
    /// would take a letter from every app); a function key may stand alone.
    init?(_ s: String) {
        let parts = s.split(separator: "+").map { $0.trimmingCharacters(in: .whitespaces) }
        guard let key = parts.last, Self.keyCodes[key] != nil else { return nil }
        code = key
        for m in parts.dropLast() {
            switch m.lowercased() {
            case "cmd", "command", "meta": cmd = true
            case "ctrl", "control": ctrl = true
            case "opt", "option", "alt": opt = true
            case "shift": shift = true
            default: return nil
            }
        }
        if !(cmd || ctrl || opt), !isFunctionKey { return nil }
    }

    var isFunctionKey: Bool { code.count >= 2 && code.first == "F" && Int(code.dropFirst()) != nil }
    var keyCode: Int { Self.keyCodes[code] ?? -1 }
    /// Canonical text, as stored: "ctrl+opt+Space".
    var text: String { ([ctrl ? "ctrl" : nil, opt ? "opt" : nil, shift ? "shift" : nil, cmd ? "cmd" : nil].compactMap { $0 } + [code]).joined(separator: "+") }
    /// As a menu shows it: "⌃⌥Space".
    var symbols: String {
        let k = code.hasPrefix("Key") || code.hasPrefix("Digit") ? String(code.last!) : code.replacingOccurrences(of: "Arrow", with: "")
        return (ctrl ? "⌃" : "") + (opt ? "⌥" : "") + (shift ? "⇧" : "") + (cmd ? "⌘" : "") + k
    }
    /// Carbon RegisterEventHotKey modifiers.
    var carbonMods: Int { (cmd ? 0x100 : 0) | (shift ? 0x200 : 0) | (opt ? 0x800 : 0) | (ctrl ? 0x1000 : 0) }
    /// NSEvent modifier flags, as com.apple.symbolichotkeys stores them.
    var cocoaMods: Int { (shift ? 0x20000 : 0) | (ctrl ? 0x40000 : 0) | (opt ? 0x80000 : 0) | (cmd ? 0x100000 : 0) }
}

/// One of macOS's own shortcuts (com.apple.symbolichotkeys), as stored there.
struct DictSystemKey { var id: Int; var enabled: Bool; var keyCode: Int; var mods: Int }

/// The macOS shortcuts a chord most often collides with, with their defaults,
/// for a Mac that never wrote them to com.apple.symbolichotkeys.
let dictSystemKeyDefaults: [(id: Int, keyCode: Int, mods: Int, name: String)] = [
    (60, 0x31, 0x40000, "select the previous input source"),
    (61, 0x31, 0xC0000, "select the next input source"),
    (64, 0x31, 0x100000, "show Spotlight"),
    (65, 0x31, 0x180000, "show the Finder search window"),
    (28, 0x14, 0x120000, "take a screenshot"),
    (29, 0x14, 0x160000, "copy a screenshot"),
    (30, 0x15, 0x120000, "take a screenshot of an area"),
    (31, 0x15, 0x160000, "copy a screenshot of an area"),
    (184, 0x17, 0x120000, "show the screenshot toolbar"),
    (32, 0x7E, 0x40000, "open Mission Control"),
    (33, 0x7D, 0x40000, "show application windows"),
    (79, 0x7B, 0x40000, "move a Space left"),
    (81, 0x7C, 0x40000, "move a Space right"),
]

/// Why a chord cannot be the dictation shortcut, or nil when it can. `system`
/// is this Mac's com.apple.symbolichotkeys; `ours` is amux's own keys.
func dictChordConflict(_ c: DictChord, system: [DictSystemKey], ours: [(chord: DictChord, what: String)]) -> String? {
    if let o = ours.first(where: { $0.chord.keyCode == c.keyCode && $0.chord.cocoaMods == c.cocoaMods }) {
        return "amux already uses \(c.symbols) to \(o.what)"
    }
    let mods = c.cocoaMods & 0x1E0000
    for s in system where s.enabled && s.keyCode == c.keyCode && s.mods & 0x1E0000 == mods {
        let name = dictSystemKeyDefaults.first { $0.id == s.id }?.name ?? "a shortcut in System Settings > Keyboard > Keyboard Shortcuts"
        return "macOS uses \(c.symbols) to \(name)"
    }
    for d in dictSystemKeyDefaults where !system.contains(where: { $0.id == d.id }) && d.keyCode == c.keyCode && d.mods == mods {
        return "macOS uses \(c.symbols) to \(d.name)"
    }
    // ⌘ with a letter, digit or ⌘Tab, ⌘` belongs to the app in front (copy, save, quit, switch).
    if c.cmd && !c.ctrl && !c.opt && !c.isFunctionKey && !c.code.hasPrefix("Arrow") && c.code != "Space" {
        return "\(c.symbols) belongs to the app in front"
    }
    return nil
}

// ── Things a take changes on this Mac and must put back ──
// A take may mute the sound, hold the Globe key's system action and switch on
// an Electron app's text for Accessibility. Each prior value is written down
// BEFORE it is changed, so a crash or a kill mid-take is put right at the next
// launch (adopt), as Athena's GlobeKeyAction.adoptLeftover does.

struct DictRestore: Codable, Equatable {
    struct Mute: Codable, Equatable { var uid: String; var how: String; var volume: Float? }
    struct Electron: Codable, Equatable { var pid: Int32; var bundle: String; var attr: String }
    var fnUsage: Int32?
    var mute: Mute?
    var electron: [Electron] = []
    var isEmpty: Bool { fnUsage == nil && mute == nil && electron.isEmpty }
}

final class DictRestoreStore {
    let url: URL
    init(url: URL) { self.url = url }
    var value: DictRestore {
        get { (try? Data(contentsOf: url)).flatMap { try? JSONDecoder().decode(DictRestore.self, from: $0) } ?? DictRestore() }
        set {
            if newValue.isEmpty { try? FileManager.default.removeItem(at: url); return }
            try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try? JSONEncoder().encode(newValue).write(to: url, options: .atomic)
        }
    }
}

/// The system output, as muting needs it. CoreAudio in the app; a file in a test.
protocol DictOutput {
    var defaultUID: String? { get }
    func muted(_ uid: String) -> Bool?          // nil: this device has no mute
    func setMuted(_ uid: String, _ on: Bool) -> Bool
    func volume(_ uid: String) -> Float?
    func setVolume(_ uid: String, _ v: Float) -> Bool
}

/// Other sound off while a take runs (Athena's muteWhileDictating), put back
/// as it was. A device already muted is left alone, and one you unmute (or
/// turn up) mid-take keeps what you chose. Returns a verdict's fields.
struct DictOutputMute {
    let out: DictOutput
    let store: DictRestoreStore

    func hold() -> String {
        guard store.value.mute == nil else { return "result=already_held" }
        guard let uid = out.defaultUID else { return "result=no_output" }
        if let m = out.muted(uid) {
            if m { return "result=already_muted" }
            var r = store.value; r.mute = .init(uid: uid, how: "mute"); store.value = r
            if out.setMuted(uid, true) { return "result=muted how=mute" }
        } else if let v = out.volume(uid) {
            if v <= 0 { return "result=already_muted" }
            var r = store.value; r.mute = .init(uid: uid, how: "volume", volume: v); store.value = r
            if out.setVolume(uid, 0) { return "result=muted how=volume" }
        } else {
            return "result=not_mutable"
        }
        var r = store.value; r.mute = nil; store.value = r
        return "result=mute_failed"
    }

    func release() -> String {
        guard let m = store.value.mute else { return "result=nothing_held" }
        var r = store.value; r.mute = nil
        defer { store.value = r }
        if m.how == "mute" {
            guard out.muted(m.uid) == true else { return "result=left how=mute why=changed_mid_take" }
            return out.setMuted(m.uid, false) ? "result=restored how=mute" : "result=restore_failed how=mute"
        }
        guard let v = m.volume, let now = out.volume(m.uid) else { return "result=left how=volume why=device_gone" }
        guard now <= 0 else { return "result=left how=volume why=changed_mid_take" }
        return out.setVolume(m.uid, v) ? "result=restored how=volume" : "result=restore_failed how=volume"
    }
}

/// The Globe key's own action (Keyboard > Press 🌐 key to) held off while a
/// take runs, so letting go of fn does not also open the emoji picker or
/// macOS's dictation. TISGetFnUsageType / TISUpdateFnUsageType in the app,
/// as Athena's helper calls them; a file in a test.
struct DictGlobeAction {
    let get: () -> Int32?
    let update: (Int32) -> Void
    let store: DictRestoreStore

    func hold() -> String {
        guard store.value.fnUsage == nil else { return "result=already_held" }
        guard let v = get() else { return "result=unavailable" }
        if v == 0 { return "result=nothing_to_hold" }
        var r = store.value; r.fnUsage = v; store.value = r
        update(0)
        return "result=held was=\(v)"
    }

    func release() -> String {
        guard let v = store.value.fnUsage else { return "result=nothing_held" }
        // Set again by hand mid-take (it is no longer 0): leave the new choice.
        let now = get()
        var r = store.value; r.fnUsage = nil; store.value = r
        if let now, now != 0 { return "result=left now=\(now)" }
        update(v)
        return "result=restored to=\(v)"
    }
}

/// Text in Electron apps (Slack, Notion, VS Code ...) is hidden from
/// Accessibility until a client sets AXManualAccessibility on the app (Athena's
/// exposeElectronText). Set before a take's context or edits are read, and put
/// back after. An app that does not know the attribute gets
/// AXEnhancedUserInterface instead. `set` returns the AXError.
struct DictElectronText {
    let get: (_ pid: Int32, _ attr: String) -> Bool?
    let set: (_ pid: Int32, _ attr: String, _ on: Bool) -> Int32
    let store: DictRestoreStore
    static let manual = "AXManualAccessibility", enhanced = "AXEnhancedUserInterface"

    func expose(pid: Int32, bundle: String) -> String {
        if store.value.electron.contains(where: { $0.pid == pid }) { return "result=already_exposed" }
        for attr in [Self.manual, Self.enhanced] {
            if get(pid, attr) == true { return "result=already_on attr=\(attr)" }
            var r = store.value; r.electron.append(.init(pid: pid, bundle: bundle, attr: attr)); store.value = r
            let st = set(pid, attr, true)
            if st == 0 { return "result=exposed attr=\(attr)" }
            r = store.value; r.electron.removeAll { $0.pid == pid }; store.value = r
            // -25205 kAXErrorAttributeUnsupported: try the other attribute.
            if st != -25205 { return "result=refused attr=\(attr) status=\(st)" }
        }
        return "result=unsupported"
    }

    /// Puts back every app this Mac exposed, but `keep`. `alive` says whether
    /// the pid is still that app (a pid can be reused after a quit).
    func restore(keep: Int32? = nil, alive: (Int32, String) -> Bool) -> Int {
        var r = store.value, n = 0
        for e in r.electron where e.pid != keep {
            if alive(e.pid, e.bundle) { _ = set(e.pid, e.attr, false); n += 1 }
        }
        r.electron.removeAll { $0.pid != keep }
        store.value = r
        return n
    }
}

/// Whether an app bundle is built on Electron.
func dictIsElectron(_ bundle: URL?) -> Bool {
    guard let b = bundle else { return false }
    return FileManager.default.fileExists(atPath: b.appendingPathComponent("Contents/Frameworks/Electron Framework.framework").path)
}

// ── What the server's Dictation settings say to the Mac (GET /api/dictation/settings) ──
// Language, the final pass and which kinds of target context cleanup may see
// (api/dictation_clean.rs). Kept on disk too, so a take with no connection
// still honours the last settings read.

struct DictServerSettings: Codable, Equatable {
    var language = ""             // "" or "auto": this Mac's own language
    var finalPass = "off"         // off | auto | always
    var kinds: [String: Bool] = ["app": true, "window_title": true]   // the server's defaults

    init() {}
    /// From the server's `settings` object; nil when it is not one.
    init?(server s: [String: Any]) {
        language = s["language"] as? String ?? ""
        finalPass = s["final_pass"] as? String ?? "off"
        if let k = s["context_kinds"] as? [String: Any] {
            kinds = [:]
            for (n, v) in k { kinds[n] = (v as? Bool) ?? false }
        } else if s["language"] == nil {
            return nil
        }
    }
    func allows(_ kind: String) -> Bool { kinds[kind] == true }

    /// Whether this take waits for the server to hear it again before it is
    /// pasted: the server's rule (dictation.rs final_pass_wanted), "auto" at 20 s.
    func finalPassWanted(ms: Int) -> Bool { finalPass == "always" || (finalPass == "auto" && ms >= 20_000) }
}

/// The locale the recognizer is asked for: nil for this Mac's own. A setting
/// naming the Mac's own language with no region ("en" on an en_GB Mac) keeps
/// the Mac's region, as it was before the setting existed.
func dictLocaleChoice(setting: String, current: String) -> String? {
    let s = setting.trimmingCharacters(in: .whitespaces)
    if s.isEmpty || s.lowercased() == "auto" { return nil }
    let lang = { (x: String) in x.split(whereSeparator: { $0 == "-" || $0 == "_" }).first.map { $0.lowercased() } ?? "" }
    let hasRegion = s.contains("-") || s.contains("_")
    if !hasRegion && lang(s) == lang(current) { return nil }
    return s.replacingOccurrences(of: "-", with: "_")
}

/// The text around the caret, from a field's value and its selected range
/// (UTF-16 offsets, as Accessibility gives them). `before` keeps its end and
/// `after` its start, so the words next to the caret survive the cut.
func dictSurrounding(_ value: String, location: Int, length: Int, keep: Int = 2000)
    -> (before: String, selection: String, after: String) {
    let u = Array(value.utf16)
    let a = max(0, min(location, u.count)), b = max(a, min(a + max(0, length), u.count))
    func str(_ s: ArraySlice<UInt16>) -> String { String(decoding: s, as: UTF16.self) }
    let before = str(u[max(0, a - keep * 2)..<a]), after = str(u[b..<min(u.count, b + keep)])
    return (String(before.suffix(keep)), str(u[a..<b]), String(after.prefix(keep / 2)))
}

/// A short hash for logs: what was captured is never logged, only its size and this.
func dictHash(_ s: String) -> String {
    var h: UInt64 = 0xcbf29ce484222325
    for b in s.utf8 { h = (h ^ UInt64(b)) &* 0x100000001b3 }
    return String(h & 0xffffffff, radix: 16)
}

// ── Fitting a take to the text at the caret ──
// A take dictated into the middle of a sentence used to land as "...and sendThe
// draft." (Athena's joinDictation does the same job.) The space, the first
// capital and a closing full stop follow what is already there. Runs on the
// Mac; the text around the caret is never sent for it.

/// Words that start a sentence and are never a name, so a capital on one came
/// only from being first. A word not listed keeps its capital: "Sarah", "Will"
/// and "March" must never be lowered, and a missed one costs a capital.
private let dictSentenceStarters: Set<String> = Set("""
    a about after again all also although always an and another any anyway are as ask at back be because been before both \
    but by call can check could did do does don't each either even every everything find first for from get give go had has \
    have he her here his how however if in instead into is isn't it it's its just keep last let let's like look make many \
    maybe me more most move much my need never next no not now of okay on once one only open or other our out over please \
    probably put read really remove run same send she should show since so some something still take tell than that that's \
    the their them then there there's these they they're this those to today tomorrow too try until up update use using very \
    want was we we'll we're we've well were what what's when where whether which while who why with without would write yes \
    yesterday yet you you'll you're you've your
    """.split(whereSeparator: { $0 == " " || $0 == "\n" }).map(String.init))

/// Terminals: the caret there is not a place in prose, and their text reads as one long value.
func dictJoinSkips(_ bundle: String) -> Bool {
    ["com.apple.Terminal", "com.googlecode.iterm2", "com.mitchellh.ghostty", "dev.warp.Warp-Stable", "net.kovidgoyal.kitty",
     "org.alacritty", "com.github.wez.wezterm"].contains(bundle)
}

/// `text` as it should go in between `before` and `after` (the characters each
/// side of the caret; "" is the start or end of the field).
func dictJoin(_ text: String, before: String, after: String, language: String) -> String {
    guard let first = text.first else { return text }
    var out = text
    let line = before.split(separator: "\n", omittingEmptySubsequences: false).last.map(String.init) ?? ""
    let prev = before.last, solid = line.last { !$0.isWhitespace }
    // Chinese, Japanese, Thai and the like put no space between words.
    let unspaced = { (c: Character) in c.unicodeScalars.contains { (0x0E00...0x0EFF).contains($0.value) || (0x2E80...0x9FFF).contains($0.value)
        || (0xF900...0xFAFF).contains($0.value) || (0xFF00...0xFFEF).contains($0.value) || (0x20000...0x3FFFF).contains($0.value) } }

    // The sentence goes on when the last mark before the caret does not end one.
    let goesOn = solid.map { $0.isLetter || $0.isNumber || ",;&)".contains($0) } ?? false
    if goesOn, first.isUppercase, language.lowercased().hasPrefix("en") {
        let word = text.prefix { $0.isLetter || $0 == "'" || $0 == "\u{2019}" }.replacingOccurrences(of: "\u{2019}", with: "'")
        if word.dropFirst().allSatisfy({ !$0.isUppercase }), dictSentenceStarters.contains(word.lowercased()) {
            out = first.lowercased() + out.dropFirst()
        }
    }
    // Text goes on after the caret too: the take's own full stop would cut the sentence.
    let next = after.first { !$0.isWhitespace || $0 == "\n" }
    if let n = next, n.isLowercase || ",;.?!".contains(n), out.hasSuffix("."), !out.hasSuffix("..") { out.removeLast() }

    if let p = prev, !p.isWhitespace, !"([{<\"'\u{2018}\u{201C}/\\@#$-_=`~".contains(p), !unspaced(p), !unspaced(first),
       first.isLetter || first.isNumber || "([\"\u{201C}$#@".contains(first) { out = " " + out }
    if let a = after.first, a.isLetter || a.isNumber, !unspaced(a), let l = out.last, !l.isWhitespace, !unspaced(l) { out += " " }
    return out
}

/// A take that ends in "press enter" (or "hit enter" / "press return"): the
/// words without it, and that Return is wanted. Only at the very end, and only
/// as its own phrase, so "tell them to press enter" with nothing before it to
/// split on still reads as said.
func dictPressEnter(_ text: String) -> (text: String, enter: Bool) {
    let trim = CharacterSet.whitespacesAndNewlines.union(CharacterSet(charactersIn: ".,!;"))
    let t = text.trimmingCharacters(in: trim)
    for phrase in ["press enter", "hit enter", "press return"] where t.lowercased().hasSuffix(phrase) {
        let head = String(t.dropLast(phrase.count))
        let kept = head.trimmingCharacters(in: .whitespacesAndNewlines)
        if kept.isEmpty { return ("", true) }
        // A pause before it (a mark), or the recognizer's capital, makes it a command.
        let marked = kept.last.map { ".,!?;:".contains($0) } ?? false
        let capital = t.dropFirst(head.count).first?.isUppercase ?? false
        guard marked || capital else { return (text, false) }
        return (kept.hasSuffix(",") || kept.hasSuffix(";") ? String(kept.dropLast()) : kept, true)
    }
    return (text, false)
}
