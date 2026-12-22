import os
import UIKit

/// The amux keyboard: one mic button that dictates into whatever field has the
/// cursor, in any app. It cannot record itself (iOS gives keyboards no
/// microphone), so it drives the amux app's keyboard session; see
/// KeyboardDictation.swift for the contract.
final class KeyboardViewController: UIInputViewController {
    private let mic = UIButton(type: .system)
    /// Bars either side of the mic that follow the take's loudness, like the
    /// iOS dictation waveform (owner, 2026-12-20).
    private let meterLeft = LevelMeter(mirrored: true)
    private let meterRight = LevelMeter(mirrored: false)
    private var meterTimer: Timer?
    private lazy var groupDefaults = group
    private let status = UILabel()
    private var take = ""
    private var waiting = false
    /// A message stays this long before the poll's own words replace it.
    private var holdStatus = Date.distantPast
    private let log = Logger(subsystem: "io.amux", category: "keyboard-dictation")
    private var poll: Timer?

    private var group: UserDefaults? { UserDefaults(suiteName: "group.com.EthanSteininger.nextup") }

    override func viewDidLoad() {
        super.viewDidLoad()
        build()
        KeyboardDictation.observe(.state) { [weak self] in self?.refresh() }
        KeyboardDictation.observe(.done) { [weak self] in self?.takeResult() }
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        waiting = false
        refresh()
        // The heartbeat can lapse while the keyboard is up (the session idles
        // out); a light poll keeps the label honest without a Darwin event.
        poll?.invalidate()
        poll = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: true) { [weak self] _ in self?.refresh() }
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        poll?.invalidate(); poll = nil
        stopMeter()
        // Leaving mid-take keeps nothing half-recorded.
        if phase() == .recording { KeyboardDictation.post(.cancel) }
    }

    // MARK: Layout

    private func key(_ title: String, _ action: Selector, label: String) -> UIButton {
        let b = UIButton(type: .system)
        b.setTitle(title, for: .normal)
        b.titleLabel?.font = .systemFont(ofSize: 20)
        b.backgroundColor = .secondarySystemBackground
        b.layer.cornerRadius = 8
        b.accessibilityLabel = label
        b.addTarget(self, action: action, for: .touchUpInside)
        b.heightAnchor.constraint(greaterThanOrEqualToConstant: 44).isActive = true
        return b
    }

    private func build() {
        let h = view.heightAnchor.constraint(equalToConstant: 216)
        h.priority = .defaultHigh
        h.isActive = true

        mic.setImage(UIImage(systemName: "mic.fill", withConfiguration: UIImage.SymbolConfiguration(pointSize: 34, weight: .semibold)), for: .normal)
        mic.tintColor = .white
        mic.backgroundColor = UIColor(red: 0.07, green: 0.45, blue: 0.45, alpha: 1)  // amux teal
        mic.layer.cornerRadius = 40
        mic.accessibilityLabel = "Dictate with amux"
        mic.addTarget(self, action: #selector(micTapped), for: .touchUpInside)
        mic.translatesAutoresizingMaskIntoConstraints = false
        mic.widthAnchor.constraint(equalToConstant: 80).isActive = true
        mic.heightAnchor.constraint(equalToConstant: 80).isActive = true

        status.font = .systemFont(ofSize: 14)
        status.textColor = .secondaryLabel
        status.textAlignment = .center
        status.numberOfLines = 2
        status.adjustsFontSizeToFitWidth = true

        var row: [UIView] = []
        if needsInputModeSwitchKey {
            let globe = key("🌐", #selector(noop), label: "Next keyboard")
            globe.addTarget(self, action: #selector(handleInputModeList(from:with:)), for: .allTouchEvents)
            row.append(globe)
        }
        row += [key("space", #selector(space), label: "Space"),
                key("⌫", #selector(backspace), label: "Delete"),
                key("return", #selector(ret), label: "Return")]
        let keys = UIStackView(arrangedSubviews: row)
        keys.spacing = 6
        keys.distribution = .fillProportionally

        let micRow = UIStackView(arrangedSubviews: [meterLeft, mic, meterRight])
        micRow.axis = .horizontal
        micRow.alignment = .center
        micRow.spacing = 14
        let stack = UIStackView(arrangedSubviews: [status, micRow, keys])
        stack.axis = .vertical
        stack.alignment = .center
        stack.spacing = 10
        stack.translatesAutoresizingMaskIntoConstraints = false
        keys.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 8),
            stack.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -8),
            stack.topAnchor.constraint(equalTo: view.topAnchor, constant: 8),
            stack.bottomAnchor.constraint(lessThanOrEqualTo: view.bottomAnchor, constant: -8),
            keys.widthAnchor.constraint(equalTo: stack.widthAnchor),
            status.widthAnchor.constraint(equalTo: stack.widthAnchor),
        ])
    }

    // MARK: State

    private func phase() -> KeyboardDictation.Phase {
        guard let g = group, KeyboardDictation.isLive(heartbeat: g.object(forKey: KeyboardDictation.Key.heartbeat) as? Double) else { return .off }
        return KeyboardDictation.Phase(rawValue: g.string(forKey: KeyboardDictation.Key.phase) ?? "") ?? .off
    }

    private func refresh() {
        guard hasFullAccess else {
            status.text = "Allow Full Access: Settings › General › Keyboard › Keyboards › amux"
            mic.alpha = 0.5
            return
        }
        mic.alpha = 1
        let now = phase()
        // Why the last take failed stays readable; the app reports itself ready
        // in the same breath, and that used to wipe the reason at once.
        if Date() < holdStatus, now == .off || now == .ready {
            if now == .ready { waiting = false }
            setMic("mic.fill", recording: false)
            return
        }
        switch now {
        case .off:
            status.text = waiting ? "Opening amux. Come back here, then tap the mic" : "Tap to start amux dictation"
            setMic("mic.fill", recording: false)
        case .ready:
            waiting = false
            status.text = "Tap to dictate"
            setMic("mic.fill", recording: false)
        case .recording:
            status.text = "Listening… tap to finish"
            setMic("stop.fill", recording: true)
            startMeter()
            return
        case .transcribing:
            status.text = "Writing it down…"
            setMic("ellipsis", recording: false)
        }
    }

    /// While recording, read the level amux publishes and draw it. A stale or
    /// missing level reads as silence, so the bars fall flat rather than
    /// freezing at the last loud moment.
    private func startMeter() {
        guard meterTimer == nil else { return }
        meterTimer = Timer.scheduledTimer(withTimeInterval: KeyboardDictation.levelInterval, repeats: true) { [weak self] _ in
            guard let self else { return }
            guard self.phase() == .recording else { self.stopMeter(); return }
            let level = KeyboardDictation.freshLevel(self.groupDefaults?.array(forKey: KeyboardDictation.Key.level)) ?? 0
            self.meterLeft.show(level); self.meterRight.show(level)
        }
    }

    private func stopMeter() {
        meterTimer?.invalidate(); meterTimer = nil
        meterLeft.show(0); meterRight.show(0)
    }

    private func setMic(_ symbol: String, recording: Bool) {
        if !recording { stopMeter() }
        mic.setImage(UIImage(systemName: symbol, withConfiguration: UIImage.SymbolConfiguration(pointSize: 34, weight: .semibold)), for: .normal)
        mic.backgroundColor = recording ? .systemRed : UIColor(red: 0.07, green: 0.45, blue: 0.45, alpha: 1)
    }

    // MARK: Actions

    @objc private func micTapped() {
        guard hasFullAccess, let g = group else { refresh(); return }
        holdStatus = .distantPast
        switch phase() {
        case .off:
            // No live session: open amux to start one. The person comes back
            // here and taps again.
            waiting = true
            openAmux()
        case .ready:
            take = UUID().uuidString
            g.set(take, forKey: KeyboardDictation.Key.take)
            // The field around the cursor, only when Dictation settings allow it.
            let kinds = g.dictionary(forKey: KeyboardDictation.Key.contextKinds) as? [String: Bool] ?? [:]
            if let c = KeyboardDictation.takeContext(take: take, before: textDocumentProxy.documentContextBeforeInput,
                                                     after: textDocumentProxy.documentContextAfterInput,
                                                     selection: textDocumentProxy.selectedText, kinds: kinds) {
                g.set(c, forKey: KeyboardDictation.Key.context)
            } else {
                g.removeObject(forKey: KeyboardDictation.Key.context)
            }
            KeyboardDictation.post(.start)
        case .recording:
            KeyboardDictation.post(.stop)
        case .transcribing:
            break
        }
        refresh()
    }

    private func say(_ text: String, seconds: Double = 8) {
        status.text = text
        holdStatus = Date().addingTimeInterval(seconds)
    }

    private func takeResult() {
        refresh()
        guard let r = KeyboardDictation.Result(group?.object(forKey: KeyboardDictation.Key.result)), r.take == take else { return }
        if !r.error.isEmpty { take = ""; say(r.error); return }
        if let text = r.insertion(for: take, before: textDocumentProxy.documentContextBeforeInput) {
            textDocumentProxy.insertText(text)
        }
        take = ""
    }

    /// A keyboard has no openURL. The documented route for extensions
    /// (extensionContext.open) is refused for keyboards, so the URL goes up the
    /// responder chain to the application, the route dictation keyboards use.
    private func openAmux() {
        // Only the application will do: a window scene earlier in the chain
        // answers the same selector name but wants a different options object.
        let app = NSClassFromString("UIApplication")
        var r: UIResponder? = self, chain: [String] = []
        while let next = r {
            chain.append(String(describing: type(of: next)))
            // UIApplication.open is marked unavailable to extensions at
            // compile time, so it is called through the runtime.
            let sel = NSSelectorFromString("openURL:options:completionHandler:")
            if let app, next.isKind(of: app), next.responds(to: sel), let imp = next.method(for: sel) {
                typealias Done = @convention(block) (Bool) -> Void
                typealias Open = @convention(c) (AnyObject, Selector, NSURL, NSDictionary, Done?) -> Void
                let done: Done = { [weak self] ok in
                    DispatchQueue.main.async { self?.opened(ok) }
                }
                unsafeBitCast(imp, to: Open.self)(next, sel, KeyboardDictation.openURL as NSURL, NSDictionary(), done)
                return
            }
            r = next.next
        }
        log.error("keyboard_dictation verdict=open_no_application chain=\(chain.joined(separator: ">"), privacy: .public)")
        opened(false)
    }

    private func opened(_ ok: Bool) {
        log.info("keyboard_dictation verdict=open_amux ok=\(ok)")
        if !ok {
            waiting = false
            say("Open the amux app, then come back here and tap the mic")
        }
    }

    @objc private func noop() {}
    @objc private func space() { textDocumentProxy.insertText(" ") }
    @objc private func backspace() { textDocumentProxy.deleteBackward() }
    @objc private func ret() { textDocumentProxy.insertText("\n") }
}

/// Five rounded bars whose heights follow a 0...1 loudness. The middle-most bar
/// (next to the mic) moves most; `mirrored` puts it on the right.
final class LevelMeter: UIView {
    private var bars: [UIView] = []
    private var heights: [NSLayoutConstraint] = []
    private let weights: [CGFloat]
    private static let minH: CGFloat = 4, maxH: CGFloat = 56

    init(mirrored: Bool) {
        let w: [CGFloat] = [0.35, 0.55, 0.75, 0.9, 1.0]
        weights = mirrored ? w : w.reversed()
        super.init(frame: .zero)
        isAccessibilityElement = false
        let row = UIStackView()
        row.axis = .horizontal
        row.alignment = .center
        row.spacing = 4
        row.translatesAutoresizingMaskIntoConstraints = false
        addSubview(row)
        for _ in weights {
            let b = UIView()
            b.backgroundColor = .systemRed
            b.layer.cornerRadius = 2.5
            b.translatesAutoresizingMaskIntoConstraints = false
            b.widthAnchor.constraint(equalToConstant: 5).isActive = true
            let h = b.heightAnchor.constraint(equalToConstant: Self.minH)
            h.isActive = true
            bars.append(b); heights.append(h)
            row.addArrangedSubview(b)
        }
        NSLayoutConstraint.activate([
            row.centerXAnchor.constraint(equalTo: centerXAnchor),
            row.centerYAnchor.constraint(equalTo: centerYAnchor),
            widthAnchor.constraint(equalToConstant: 41),
            heightAnchor.constraint(equalToConstant: Self.maxH),
        ])
        show(0)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    func show(_ level: Double) {
        let l = CGFloat(min(max(level, 0), 1))
        for (i, h) in heights.enumerated() {
            // A little per-bar jitter keeps a steady tone from reading as a block.
            let jitter = l > 0.02 ? CGFloat.random(in: 0.85...1.0) : 1
            h.constant = Self.minH + (Self.maxH - Self.minH) * l * weights[i] * jitter
        }
        alpha = l > 0.02 ? 1 : 0.35
        UIView.animate(withDuration: KeyboardDictation.levelInterval, delay: 0, options: [.beginFromCurrentState, .allowUserInteraction]) {
            self.layoutIfNeeded()
        }
    }
}
