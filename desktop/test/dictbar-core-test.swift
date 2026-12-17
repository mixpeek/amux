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

        print(fails == 0 ? "PASS: \(ran) checks" : "\(fails) of \(ran) FAILED")
        exit(fails == 0 ? 0 : 1)
    }
}
