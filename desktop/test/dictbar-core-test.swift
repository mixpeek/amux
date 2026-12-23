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
