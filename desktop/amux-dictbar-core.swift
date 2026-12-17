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
