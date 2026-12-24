// Unit check of desktop/amux-dictbar-core.swift: where the dictation bar sits on
// each display, the dictionary overriding the transcript (the server runs the
// same cases), and what an edit teaches.
//   xcrun swiftc -parse-as-library -o /tmp/dictbarcore desktop/amux-dictbar-core.swift desktop/test/dictbar-core-test.swift && /tmp/dictbarcore
import Foundation
import CoreGraphics

var fails = 0, ran = 0
func check(_ label: String, _ ok: Bool, _ detail: @autoclosure () -> String = "") {
    ran += 1
    print(ok ? "  ok   \(label)" : "  FAIL \(label): \(detail())")
    if !ok { fails += 1 }
}

@main struct DictBarCoreTest {
    static func main() {
        buttons()
        // ── Two displays: a wide one at the origin and a laptop to its left. ──
        let wide = CGRect(x: 0, y: 125, width: 2560, height: 1285), lap = CGRect(x: -1512, y: 0, width: 1512, height: 900)
        var s = DictBarSpots()
        check("a new bar docks at the bottom, wherever", s.spot(on: "wide").dock == .bottom && s.display(of: ["wide", "lap"], fallback: "lap") == "lap")
        s.put(.free, centre: CGPoint(x: 640, y: 125 + 1285 * 0.75), in: wide, display: "wide")
        check("let go anywhere, it stays there", s.spot(on: "wide").dock == .free && abs(s.spot(on: "wide").x - 0.25) < 0.001 && abs(s.spot(on: "wide").y - 0.75) < 0.001, "\(s)")
        check("and it lives on that display", s.display(of: ["lap", "wide"], fallback: "lap") == "wide")
        check("unplugged, it shows on the other one, at the same relative place", s.display(of: ["lap"], fallback: "lap") == "lap" && s.spot(on: "lap").x == s.spot(on: "wide").x)
        check("plugged back in, it goes home", s.display(of: ["lap", "wide"], fallback: "lap") == "wide")
        s.put(.right, centre: .zero, in: lap, display: "lap")
        check("each display keeps its own place", s.spot(on: "lap").dock == .right && s.spot(on: "wide").dock == .free)
        let back = try! JSONDecoder().decode(DictBarSpots.self, from: JSONEncoder().encode(s))
        check("a relaunch reads the same places back", back == s)

        let pill = CGSize(width: 44, height: 10), hover = CGSize(width: 64, height: 26), label = CGSize(width: 130, height: 26)
        let at = s.spot(on: "wide")
        let idle = dictBarFreeLayout(spot: at, pill: pill, label: .zero, in: wide)
        check("the pill is centred on the spot", abs(idle.frame.midX - 640) <= 1 && abs(idle.frame.midY - (125 + 1285 * 0.75)) <= 1, "\(idle)")
        let over = dictBarFreeLayout(spot: at, pill: hover, label: label, in: wide)
        check("hovering grows it in place, with the label above", abs(over.frame.minX + over.pill.midX - 640) <= 1 && over.label.minY >= over.pill.maxY, "\(over)")
        for (x, y) in [(0.0, 0.0), (1.0, 1.0), (0.0, 1.0), (1.0, 0.0), (0.5, 1.0)] {
            for (p, l) in [(pill, CGSize.zero), (hover, label), (CGSize.zero, CGSize(width: 300, height: 26))] {
                let f = dictBarFreeLayout(spot: .init(place: "free", x: x, y: y), pill: p, label: l, in: lap)
                let apart = f.pill == .zero || f.label == .zero || !f.pill.intersects(f.label)
                check("at \(x),\(y) it is all on screen (pill \(Int(p.width)), label \(Int(l.width)))", lap.contains(f.frame) && apart, "\(f)")
            }
        }

        // ── The dictionary, in the cases the server runs. ──
        let path = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("fixtures/dictionary-override.json")
        let f = try! JSONSerialization.jsonObject(with: Data(contentsOf: path)) as! [String: Any]
        let rows = (f["dictionary"] as! [[String]]).map { DictRow(heard: $0[0], written: $0[1]) }
        let cases = f["cases"] as! [[String]]
        check("the shared cases are there", cases.count >= 10)
        for c in cases { check("\(c[0].debugDescription) is written \(c[1].debugDescription)", dictApply(c[0], rows) == c[1], dictApply(c[0], rows).debugDescription) }

        // ── What an edit teaches. ──
        func taught(_ d: String, _ a: String) -> [String] {
            dictCorrections(dictated: d, before: d, after: a).filter { dictTaught(from: $0.0, to: $0.1) }.map { "\($0.0)->\($0.1)" }
        }
        check("one fixed name", taught("ping mix peak about pricing", "ping Mixpeek about pricing") == ["mix peak->Mixpeek"])
        check("a name fixed while a sentence is added",
              taught("ping mix peak about pricing", "ping Mixpeek about pricing. Also ask them to send the signed contract by Friday morning at the latest.") == ["mix peak->Mixpeek"],
              "\(taught("ping mix peak about pricing", "ping Mixpeek about pricing. Also ask them to send the signed contract by Friday morning at the latest."))")
        check("two names in one edit", taught("ask cooper netties and pie torch today", "ask Kubernetes and PyTorch today") == ["cooper netties->Kubernetes", "pie torch->PyTorch"],
              "\(taught("ask cooper netties and pie torch today", "ask Kubernetes and PyTorch today"))")
        check("a rewritten sentence teaches nothing", taught("ship the pricing page today", "I think we should wait on that") == [])

        keysAndRestores()
        doubleTapAndPrefs()
        cleanupInputs()
        joins()
        pressEnter()
        print(fails == 0 ? "PASS: \(ran) checks" : "\(fails) of \(ran) FAILED")
        exit(fails == 0 ? 0 : 1)
    }
}

/// 🌐🌐 starts a hands-free take in any app; the prefs file from before it still reads.
func doubleTapAndPrefs() {
    var d = DictDoubleTap()
    check("one tap is not a double tap", !d.tap(pressed: 0, released: 0.1))
    check("a second tap soon after is", d.tap(pressed: 0.3, released: 0.38))
    check("and the count starts again after it", !d.tap(pressed: 0.5, released: 0.55))
    d.reset()
    _ = d.tap(pressed: 10, released: 10.1)
    check("a second tap too late is a first tap", !d.tap(pressed: 10.7, released: 10.75) && d.tap(pressed: 10.9, released: 10.95))
    d.reset()
    _ = d.tap(pressed: 20, released: 20.1)
    check("a long press between breaks the pair", !d.tap(pressed: 20.2, released: 20.9) && !d.tap(pressed: 21.0, released: 21.05))

    let old = #"{"holdKey":"fn","toggleChord":"","muteOutput":true}"#.data(using: .utf8)!
    let p = try? JSONDecoder().decode(DictMacPrefs.self, from: old)
    check("a prefs file from before double tap still reads, and double tap is on", p?.muteOutput == true && p?.doubleTapOn == true, "\(String(describing: p))")
    var off = p ?? DictMacPrefs(); off.doubleTap = false
    let back = (try? JSONEncoder().encode(off)).flatMap { try? JSONDecoder().decode(DictMacPrefs.self, from: $0) }
    check("off is kept", back?.doubleTapOn == false)
}

/// The hold key, the toggle shortcut, and what a take changes and puts back.
func keysAndRestores() {
    // ── Hold keys: the device bit tells the right key from the left. ──
    check("fn down and up", DictHoldKey.fn.isDown(keyCode: 63, flags: 0x800100) == true && DictHoldKey.fn.isDown(keyCode: 63, flags: 0x100) == false)
    check("right option down", DictHoldKey.rightOption.isDown(keyCode: 61, flags: 0x80140) == true)
    check("right option up while left option is held", DictHoldKey.rightOption.isDown(keyCode: 61, flags: 0x80120) == false)
    check("left option is not the right option", DictHoldKey.rightOption.isDown(keyCode: 58, flags: 0x80120) == nil)
    check("right command down", DictHoldKey.rightCommand.isDown(keyCode: 54, flags: 0x100110) == true)
    check("a new Mac holds fn", DictMacPrefs().hold == .fn && DictMacPrefs(holdKey: "nonsense").hold == .fn)

    // ── The toggle shortcut. ──
    let c = DictChord("ctrl+opt+shift+KeyD")
    check("a chord reads back canonical", c?.text == "ctrl+opt+shift+KeyD" && c?.symbols == "⌃⌥⇧D" && c?.keyCode == 0x02, "\(String(describing: c))")
    check("modifier order does not matter", DictChord("cmd+ctrl+Space")?.text == "ctrl+cmd+Space")
    check("Carbon and Cocoa modifiers", c?.carbonMods == 0x1A00 && c?.cocoaMods == 0xE0000)
    check("a plain letter is refused", DictChord("KeyD") == nil && DictChord("shift+KeyD") == nil)
    check("a function key may stand alone", DictChord("F5")?.keyCode == 0x60)
    check("an unknown key is refused", DictChord("ctrl+Banana") == nil && DictChord("hyper+KeyD") == nil)
    let ours: [(chord: DictChord, what: String)] = [(DictChord(code: "Space", opt: true), "open Quick Ask")]
    check("amux's own key is refused, named", dictChordConflict(DictChord("opt+Space")!, system: [], ours: ours) == "amux already uses ⌥Space to open Quick Ask")
    check("macOS's default input-source key is refused when the Mac never wrote it",
          dictChordConflict(DictChord("ctrl+Space")!, system: [], ours: ours)?.contains("input source") == true)
    check("but not when this Mac turned it off",
          dictChordConflict(DictChord("ctrl+Space")!, system: [DictSystemKey(id: 60, enabled: false, keyCode: 0x31, mods: 0x40000)], ours: ours) == nil)
    check("a shortcut this Mac moved to ⌃⌥D is refused",
          dictChordConflict(DictChord("ctrl+opt+KeyD")!, system: [DictSystemKey(id: 999, enabled: true, keyCode: 0x02, mods: 0xC0000)], ours: ours)?.hasPrefix("macOS uses ⌃⌥D") == true)
    check("⌘ with a letter belongs to the app in front", dictChordConflict(DictChord("cmd+KeyC")!, system: [], ours: ours) != nil)
    check("⌃⌥⇧D is free", dictChordConflict(c!, system: [], ours: ours) == nil)

    // ── Restores, in a store a crash leaves behind. ──
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("dictbar-core-\(getpid())")
    try? FileManager.default.removeItem(at: dir)
    let store = DictRestoreStore(url: dir.appendingPathComponent("restore.json"))
    final class Out: DictOutput {
        var uid: String? = "spk", mute: Bool? = false, vol: Float? = 0.6, sets = 0
        var defaultUID: String? { uid }
        func muted(_ u: String) -> Bool? { u == uid ? mute : nil }
        func setMuted(_ u: String, _ on: Bool) -> Bool { sets += 1; mute = on; return true }
        func volume(_ u: String) -> Float? { u == uid ? vol : nil }
        func setVolume(_ u: String, _ v: Float) -> Bool { sets += 1; vol = v; return true }
    }
    let o = Out()
    var m = DictOutputMute(out: o, store: store)
    check("a take mutes the output", m.hold() == "result=muted how=mute" && o.mute == true && store.value.mute?.uid == "spk")
    check("and its end unmutes it", m.release() == "result=restored how=mute" && o.mute == false && store.value.mute == nil)
    o.mute = true
    check("an output already muted is left alone", m.hold() == "result=already_muted" && m.release() == "result=nothing_held" && o.mute == true)
    o.mute = false
    _ = m.hold(); o.mute = false
    check("unmuted by you mid-take, it stays as you set it", m.release().contains("changed_mid_take") && o.mute == false)
    o.mute = nil
    check("a device with no mute is turned down", m.hold() == "result=muted how=volume" && o.vol == 0)
    // The app is killed here: a new copy reads the store and puts it back.
    m = DictOutputMute(out: o, store: DictRestoreStore(url: store.url))
    check("a kill mid-take is put right at the next launch", m.release() == "result=restored how=volume" && o.vol == 0.6, "\(String(describing: o.vol))")
    check("and the store is gone", !FileManager.default.fileExists(atPath: store.url.path))

    var fn: Int32 = 2
    let g = DictGlobeAction(get: { fn }, update: { fn = $0 }, store: store)
    check("the Globe key's action is held off for a take", g.hold() == "result=held was=2" && fn == 0)
    check("held once, not twice", g.hold() == "result=already_held" && store.value.fnUsage == 2)
    check("and comes back after", g.release() == "result=restored to=2" && fn == 2 && store.value.fnUsage == nil)
    fn = 0
    check("Do Nothing needs no hold", g.hold() == "result=nothing_to_hold" && store.value.fnUsage == nil)
    fn = 3; _ = g.hold(); fn = 1
    check("changed by hand mid-take, the new choice stays", g.release() == "result=left now=1" && fn == 1)

    var attrs: [String: Bool] = [:], unsupported = Set<String>()
    let e = DictElectronText(get: { _, a in attrs[a] }, set: { _, a, on in
        if unsupported.contains(a) { return -25205 }
        attrs[a] = on; return 0 }, store: store)
    check("an Electron app's text is switched on", e.expose(pid: 42, bundle: "com.tinyspeck.slackmacgap") == "result=exposed attr=AXManualAccessibility" && attrs["AXManualAccessibility"] == true)
    check("and off again, only by whoever switched it on", e.restore(alive: { _, _ in true }) == 1 && attrs["AXManualAccessibility"] == false && store.value.electron.isEmpty)
    attrs["AXManualAccessibility"] = true
    check("an app already on is left on", e.expose(pid: 42, bundle: "x").hasPrefix("result=already_on") && e.restore(alive: { _, _ in true }) == 0 && attrs["AXManualAccessibility"] == true)
    attrs = [:]; unsupported = ["AXManualAccessibility"]
    check("an app without the manual switch gets AXEnhancedUserInterface", e.expose(pid: 7, bundle: "x") == "result=exposed attr=AXEnhancedUserInterface")
    check("a quit app is not touched when put back", e.restore(alive: { _, _ in false }) == 0 && attrs["AXEnhancedUserInterface"] == true && store.value.electron.isEmpty)
    unsupported = []; attrs = [:]
    _ = e.expose(pid: 1, bundle: "a"); attrs = [:]; _ = e.expose(pid: 2, bundle: "b")
    check("the next take's app is kept when the others are put back", e.restore(keep: 2, alive: { _, _ in true }) == 1 && store.value.electron.map(\.pid) == [2])
    try? FileManager.default.removeItem(at: dir)
}

/// What the bar sends for cleanup: the server's settings, the language, the text around the caret.
func cleanupInputs() {
    let d = DictServerSettings()
    check("before the server is read, only app and window title may be sent", d.allows("app") && d.allows("window_title") && !d.allows("surrounding") && !d.allows("url"))
    let s = DictServerSettings(server: ["language": "pt-BR", "final_pass": "auto",
                                        "context_kinds": ["app": true, "window_title": false, "surrounding": true, "url": false]])
    check("the server's switches are read", s?.language == "pt-BR" && s?.allows("surrounding") == true && s?.allows("window_title") == false && s?.allows("selection") == false)
    check("auto waits for the final pass on a long take only", s?.finalPassWanted(ms: 25_000) == true && s?.finalPassWanted(ms: 5_000) == false)
    check("off never waits", DictServerSettings().finalPassWanted(ms: 600_000) == false)
    check("not a settings object", DictServerSettings(server: ["error": "x"]) == nil)
    check("auto and empty keep the Mac's language", dictLocaleChoice(setting: "auto", current: "en_GB") == nil && dictLocaleChoice(setting: "", current: "en_GB") == nil)
    check("the default en keeps an en_GB Mac's region", dictLocaleChoice(setting: "en", current: "en_GB") == nil)
    check("another language is asked for", dictLocaleChoice(setting: "pt-BR", current: "en_US") == "pt_BR" && dictLocaleChoice(setting: "fr", current: "en_US") == "fr")
    let v = "Status update: the pricing page 😀 is live. Thanks"
    let at = Array("Status update: the pricing page 😀 ".utf16).count
    let r = dictSurrounding(v, location: at, length: Array("is live".utf16).count)
    check("around the caret, by UTF-16 offsets", r.before == "Status update: the pricing page 😀 " && r.selection == "is live" && r.after == ". Thanks", "\(r)")
    let long = String(repeating: "a", count: 5000) + "|" + String(repeating: "b", count: 5000)
    let c = dictSurrounding(long, location: 5000, length: 0)
    check("before keeps its end, after its start", c.before.count == 2000 && c.after.count == 1000 && c.before.hasSuffix("a") && c.after.hasPrefix("|"))
    check("a caret past the end is the end", dictSurrounding("abc", location: 99, length: 5) == ("abc", "", ""))
    check("the log hash is stable and short", dictHash("x") == dictHash("x") && dictHash("x") != dictHash("y") && dictHash("x").count <= 8)
}

/// The space, the capital and the full stop follow the text at the caret.
func joins() {
    func j(_ t: String, _ b: String, _ a: String = "", _ l: String = "en_US") -> String { dictJoin(t, before: b, after: a, language: l) }
    check("an empty field takes the words as they are", j("The draft is ready.", "") == "The draft is ready.")
    check("mid-sentence: a space and no capital", j("The draft today.", "Please send") == " the draft today.", j("The draft today.", "Please send"))
    check("a space already there is not doubled", j("The draft.", "Please send ") == "the draft.")
    check("after a full stop the capital stays", j("The draft is ready.", "Hi Sam.") == " The draft is ready.")
    check("a new line starts a sentence", j("The draft is ready.", "Hi Sam,\n") == "The draft is ready.")
    check("after a colon the capital stays", j("The draft.", "Status:") == " The draft.")
    check("a name keeps its capital", j("Sarah agreed.", "and then") == " Sarah agreed." && j("Will is out.", "today") == " Will is out.")
    check("I and acronyms keep theirs", j("I agree.", "yes,") == " I agree." && j("API keys.", "the") == " API keys.")
    check("a curly apostrophe is the same word", j("It\u{2019}s fine.", "I think ") == "it\u{2019}s fine.")
    check("no space after an opening mark", j("The plan", "(") == "The plan" && j("sam", "@") == "sam")
    check("between two words: spaced both sides, no full stop", j("Really.", "it is ", "good") == "really good".replacingOccurrences(of: "good", with: ""), j("Really.", "it is ", "good"))
    check("before a comma the full stop goes", j("The draft.", "send ", ", then call") == "the draft")
    check("before a new sentence the full stop stays", j("The draft.", "send ", " Then call") == "the draft.")
    check("German nouns are left alone", j("Die Karte.", "und ", "", "de") == "Die Karte.")
    check("Japanese takes no space", j("\u{4ECA}\u{65E5}", "\u{660E}\u{65E5}", "", "ja") == "\u{4ECA}\u{65E5}")
    check("a terminal is skipped", dictJoinSkips("com.apple.Terminal") && !dictJoinSkips("com.apple.Notes"))
}

/// The bar's three buttons: where they are, and what a press does.
func buttons() {
    for v in [false, true] {
        let b = dictBarButtons(vertical: v), all = CGRect(origin: .zero, size: b.size), name = v ? "upright" : "level"
        let mid = CGPoint(x: b.size.width / 2, y: b.size.height / 2)
        check("\(name): the middle, where the resting pill was, is Dictate", b.rects.first { $0.rect.contains(mid) }?.button == .dictate)
        // The resting pill, 40 by 8: none of it may become a recording button.
        let rest = v ? CGRect(x: mid.x - 4, y: mid.y - 20, width: 8, height: 40) : CGRect(x: mid.x - 20, y: mid.y - 4, width: 40, height: 8)
        check("\(name): the whole resting pill is under Dictate", b.rects.first { $0.button == .dictate }!.rect.contains(rest))
        check("\(name): three buttons, inside the pill, none over another", b.rects.count == 3 && b.rects.allSatisfy { all.contains($0.rect) }
              && !b.rects.contains { x in b.rects.contains { $0.button != x.button && $0.rect.intersects(x.rect) } })
    }
    let up = dictBarButtons(vertical: true).rects
    check("upright: Notetaker is at the top", up[0].button == .notes && up[0].rect.minY > up[1].rect.minY && up[1].rect.minY > up[2].rect.minY)
    func r(_ a: Bool, _ f: Bool, _ led: Bool, _ only: Bool = false) -> DictBarRecording { DictBarRecording(active: a, filming: f, screenLed: led, screenOnly: only) }
    check("nothing runs: both start", r(false, false, false).notes.act == .startNotes && r(false, false, false).screen.act == .startScreen && !r(false, false, false).any)
    check("a stale screen mark does not matter with nothing running", r(false, false, true) == r(false, false, false))
    check("notes run: stop them, or add the screen to the same recording", r(true, false, false).notes.act == .stop && r(true, false, false).screen.act == .addScreen && !r(true, false, false).screen.on)
    check("notes with the screen: the picture stops alone", r(true, true, false).notes.act == .stop && r(true, true, false).screen.act == .dropScreen)
    check("a screen recording: either button stops it all", r(true, true, true).notes.act == .stop && r(true, true, true).screen.act == .stop)
    check("a screen recording whose picture was lost still stops", r(true, false, true).screen.act == .stop)
    check("the older screen recorder stops from here too", r(false, false, false, true).screen.act == .stopScreenOnly && r(false, false, false, true).notes.act == .startNotes)
}

/// "press enter" at the end is a command; inside a sentence it is words.
func pressEnter() {
    func p(_ t: String) -> String { let r = dictPressEnter(t); return (r.enter ? "ENTER " : "") + r.text }
    check("said after a full stop", p("Ship it today. Press enter.") == "ENTER Ship it today.", p("Ship it today. Press enter."))
    check("said after a comma", p("Ship it today, press enter") == "ENTER Ship it today", p("Ship it today, press enter"))
    check("said alone", p("Press enter.") == "ENTER ")
    check("part of a sentence stays words", p("Tell them to press enter.") == "Tell them to press enter.")
    check("in the middle stays words", p("Press enter. Then wait.") == "Press enter. Then wait.")
    check("off until asked for, and an older file still reads", !DictMacPrefs().pressEnterOn
          && (try? JSONDecoder().decode(DictMacPrefs.self, from: Data(#"{"holdKey":"fn","toggleChord":"","muteOutput":true}"#.utf8)))?.muteOutput == true)
}
