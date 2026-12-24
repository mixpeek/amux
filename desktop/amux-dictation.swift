import Cocoa
import WebKit
import AVFoundation
import CoreAudio

// Dictation in the Mac app: the page asks (app.js _dictNativeStart), the app
// listens and recognizes on device (amux-dictation-core.swift), and the page
// gets the text back and puts it where you were typing. Holding 🌐 dictates
// until you let go (amux-workspace.swift sends "Globe Hold" and "Globe
// Release"), the way Wispr Flow's fn key does.
//
// Messages from the page (amuxDictation): {op: "start", hints: [String],
// input: String (the microphone's name from Dictation settings, "" = default),
// take: String}, {op: "stop", take}, {op: "cancel", take}. Each page runs its
// own take, so a stop or cancel names the take it means (AF-1802). Back to the page (window._dictNativeEvent):
// {type: "started"}, {type: "level", v}, {type: "notice", why}, {type: "unavailable", why} (the
// page then records the take itself, as in a browser), {type: "error", why},
// and {type: "done", text, audio (base64 AAC), mime, ms, finish_ms}.
// Every event carries the page's `take` id from its start, so a page that is
// sent an event for a take it does not hold passes it on (AF-1783).

final class NativeDictation {
    static let shared = NativeDictation()

    /// One page's take. Every window and pane dictates into its own composer,
    /// at the same time if it likes (owner, 2026-12-11: "Both windows must be
    /// able to dictate"). Before, the app held ONE take: a second window was
    /// told busy, or told nothing when the two windows shared a content
    /// controller, and its pill sat on recording; and a stop from either page
    /// stopped whichever take was running (AF-1802). Each take has its own
    /// engine and analyzer (amux-dictation-core.swift), so two can listen to
    /// the microphone at once.
    private final class Session {
        weak var page: DashboardWindowController?
        let tag: String
        var take: AnyObject?          // DictationTake, macOS 26
        var starting = true
        var stopAsked = false
        var cancelled = false
        var feeding = false
        init(page: DashboardWindowController, tag: String) { self.page = page; self.tag = tag }
    }

    /// Running or starting takes, by the page's take id.
    private var sessions: [String: Session] = [:]
    private var newest = ""

    /// The page whose take started last, if one is running. 🌐 goes there
    /// rather than to the focused page (owner, 2026-11-17: a take kept running
    /// in one worker's page while 🌐 in another worker's page started a second).
    var owner: DashboardWindowController? { (sessions[newest] ?? sessions.values.first)?.page }

    func message(_ d: [String: Any], from c: DashboardWindowController) {
        let tag = (d["take"] as? String) ?? ""
        switch d["op"] as? String {
        case "start":
            // Dictation into other apps uses the same words and microphone (amux-dictbar.swift).
            // The first server's only: another server's names do not belong in them.
            if let u = c.webView.url, c.app?.isServerURL(u) ?? false {
                GlobalDictation.shared.hints = (d["hints"] as? [String]) ?? []
                GlobalDictation.shared.input = (d["input"] as? String) ?? ""
            }
            start(hints: (d["hints"] as? [String]) ?? [], input: (d["input"] as? String) ?? "", tag: tag, page: c)
        case "stop": if let s = session(tag, c) { stop(s) }
        case "cancel": if let s = session(tag, c) { cancel(s) }
        default: break
        }
    }

    /// The take a stop or cancel means: by its id, or for a page that sent
    /// none (one loaded before take ids), the take that page started.
    private func session(_ tag: String, _ c: DashboardWindowController) -> Session? {
        if !tag.isEmpty, let s = sessions[tag] { return s }
        let s = sessions.values.first(where: { $0.page === c })
        if s == nil { dlog("verdict=dictation_native_take_unknown take=\(tag) view=\(c.viewHash)") }
        return s
    }

    private func end(_ s: Session) {
        if sessions[s.tag] === s { sessions[s.tag] = nil }
        if newest == s.tag { newest = sessions.keys.first ?? "" }
        if sessions.isEmpty { GlobalDictation.shared.pageTake(false) }
    }

    private func send(_ ev: [String: Any], to c: DashboardWindowController?, tag: String) {
        var ev = ev
        if ev["take"] == nil, !tag.isEmpty { ev["take"] = tag }
        guard let c = c, let data = try? JSONSerialization.data(withJSONObject: ev),
              let json = String(data: data, encoding: .utf8) else { return }
        c.webView.evaluateJavaScript("typeof window._dictNativeEvent === 'function' && window._dictNativeEvent(\(json))", completionHandler: nil)
    }

    private func start(hints: [String], input: String, tag: String, page c: DashboardWindowController) {
        // One take per PAGE: a page asking again while its own take runs is
        // told so. Another page's take is no reason to refuse.
        if let held = sessions.values.first(where: { $0.page === c }) {
            dlog("verdict=dictation_native_busy view=\(c.viewHash) holds=\(held.tag)")
            send(["type": "busy"], to: c, tag: tag)
            return
        }
        guard #available(macOS 26.0, *) else {
            send(["type": "unavailable", "why": "on-device dictation needs macOS 26"], to: c, tag: tag)
            return
        }
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .denied, .restricted:
            dlog("verdict=dictation_native_mic_denied view=\(c.viewHash)")
            send(["type": "error", "why": "The microphone is off for amux. Turn it on in System Settings → Privacy & Security → Microphone."], to: c, tag: tag)
            return
        case .notDetermined:
            // Heard, and waiting for the person: silence would read as an app that cannot dictate.
            send(["type": "level", "v": 0], to: c, tag: tag)
            activateApp()
            AVCaptureDevice.requestAccess(for: .audio) { ok in
                DispatchQueue.main.async {
                    dlog("verdict=mic_permission_\(ok ? "granted" : "refused") view=\(c.viewHash) for=dictation")
                    if ok { self.start(hints: hints, input: input, tag: tag, page: c) }
                    else { self.send(["type": "error", "why": "amux was not allowed the microphone."], to: c, tag: tag) }
                }
            }
            return
        default: break
        }
        let key = tag.isEmpty ? "untagged-\(c.viewHash)" : tag
        let s = Session(page: c, tag: key)
        sessions[key] = s
        newest = key
        GlobalDictation.shared.pageTake(true)
        let t0 = Date()
        Task { @MainActor in
            do {
                let t = try await DictationTake(hints: hints)
                s.starting = false
                if s.cancelled { t.cancel(); self.end(s); return }
                t.onLevel = { [weak self, weak s] v in
                    guard let self = self, let s = s else { return }
                    self.send(["type": "level", "v": (v * 100).rounded() / 100], to: s.page, tag: tag)
                }
                if desktopTestMode, let path = ProcessInfo.processInfo.environment["AMUX_DESKTOP_DICTATION_FILE"] {
                    try self.feedFile(path, into: t, session: s)
                } else {
                    if let why = try t.startMic(input: input) { self.send(["type": "notice", "why": why], to: s.page, tag: tag) }
                    self.watchForSilence(t, session: s)
                }
                s.take = t
                chime("Tink")
                let setupMs = Int(Date().timeIntervalSince(t0) * 1000)
                dlog("verdict=dictation_native_started setup_ms=\(setupMs) hints=\(hints.count) view=\(c.viewHash) take=\(key) running=\(self.sessions.count)")
                self.send(["type": "started", "setup_ms": setupMs], to: s.page, tag: tag)
                if s.stopAsked { self.stop(s) }
            } catch {
                s.starting = false
                self.end(s)
                if case DictationError.unavailable(let why) = error {
                    dlog("verdict=dictation_native_unavailable why=\(why)")
                    self.send(["type": "unavailable", "why": why], to: c, tag: tag)
                } else {
                    dlog("verdict=dictation_native_failed stage=start error=\(error.localizedDescription)")
                    self.send(["type": "error", "why": "Dictation could not start: \(error.localizedDescription)"], to: c, tag: tag)
                }
            }
        }
    }

    /// A microphone that delivers nothing (no permission for this build, a
    /// dead device) is said, rather than a take of silence.
    @available(macOS 26.0, *)
    private func watchForSilence(_ t: DictationTake, session s: Session) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self, weak t, weak s] in
            guard let self = self, let t = t, let s = s, s.take === t, t.buffersSeen == 0 else { return }
            dlog("verdict=dictation_native_no_input")
            let page = s.page
            self.cancel(s)
            self.send(["type": "error", "why": "The microphone gives no audio. If amux was just updated, allow it again in System Settings → Privacy & Security → Microphone."], to: page, tag: s.tag)
        }
    }

    /// AMUX_DESKTOP_DICTATION_FILE (test copies only): this file is the
    /// microphone, as fast as it reads (a timed feed fell behind on a loaded
    /// machine), so a test hears a known take without recording the room.
    @available(macOS 26.0, *)
    private func feedFile(_ path: String, into t: DictationTake, session s: Session) throws {
        let f = try AVAudioFile(forReading: URL(fileURLWithPath: path))
        s.feeding = true
        Task.detached { [weak s] in
            let chunk: AVAudioFrameCount = 1600
            var fed = 0
            while s?.feeding == true, f.framePosition < f.length,
                  let b = AVAudioPCMBuffer(pcmFormat: f.processingFormat, frameCapacity: chunk) {
                guard (try? f.read(into: b, frameCount: chunk)) != nil, b.frameLength > 0 else { break }
                t.ingest(b)
                fed += Int(b.frameLength)
                await Task.yield()
            }
            dlog("verdict=dictation_test_file_fed frames=\(fed) of=\(f.length) rate=\(f.processingFormat.sampleRate)")
        }
    }

    /// A quiet sound as listening starts and stops, as Wispr Flow does. None in a test copy.
    private func chime(_ name: String) {
        guard !desktopTestMode, let s = NSSound(named: name) else { return }
        s.volume = 0.3
        s.play()
    }

    private func stop(_ s: Session) {
        if s.starting { s.stopAsked = true; return }
        guard #available(macOS 26.0, *), let t = s.take as? DictationTake else { end(s); return }
        s.take = nil
        s.feeding = false
        end(s)
        chime("Pop")
        let c = s.page, tag = s.tag
        Task { @MainActor in
            do {
                let r = try await t.finish()
                let words = r.text.split(whereSeparator: { $0.isWhitespace }).count
                dlog("verdict=dictation_native_done words=\(words) ms=\(r.ms) finish_ms=\(r.finishMs) audio_bytes=\(r.audio?.count ?? 0) take=\(tag) running=\(self.sessions.count)")
                self.send(["type": "done", "text": r.text, "audio": r.audio?.base64EncodedString() ?? "", "mime": "audio/mp4",
                           "ms": r.ms, "finish_ms": r.finishMs,
                           // For a page whose save is slow: the words with your dictionary applied.
                           "corrected": dictApply(r.text, GlobalDictation.shared.dictionary)], to: c, tag: tag)
            } catch {
                dlog("verdict=dictation_native_failed stage=finish error=\(error.localizedDescription)")
                self.send(["type": "error", "why": "Dictation failed: \(error.localizedDescription)"], to: c, tag: tag)
            }
        }
    }

    private func cancel(_ s: Session) {
        s.cancelled = true
        s.feeding = false
        guard #available(macOS 26.0, *), let t = s.take as? DictationTake else {
            if !s.starting { end(s) }
            return
        }
        s.take = nil
        end(s)
        t.cancel()
        dlog("verdict=dictation_native_cancelled take=\(s.tag)")
    }
}

/// Microphones coming and going (owner, 2026-11-21: "a little notification when a
/// microphone is connected or disconnected and the dictation is using it or not").
/// CoreAudio says when the device list or the default input changes; after the
/// change settles, the page you are in is told what came and went
/// (window._dictMicsChanged in app.js), and it says whether dictation uses it, since
/// the microphone chosen in Dictation settings lives in the page.
final class MicWatch {
    static let shared = MicWatch()
    private var known: [String]?
    private var lastDefault = ""
    private var settle: DispatchWorkItem?
    /// amux://test/mics: inputs a test copy pretends are connected, and its default.
    var testExtra: [String] = []
    var testDefault: String?

    func start() {
        known = inputs()
        lastDefault = defaultName()
        dlog("verdict=mic_watch_started inputs=\(known?.count ?? 0)")
        let sys = AudioObjectID(kAudioObjectSystemObject)
        for sel in [kAudioHardwarePropertyDevices, kAudioHardwarePropertyDefaultInputDevice] {
            var a = AudioObjectPropertyAddress(mSelector: sel, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
            let st = AudioObjectAddPropertyListenerBlock(sys, &a, DispatchQueue.main) { [weak self] _, _ in self?.changed() }
            if st != noErr { dlog("verdict=mic_watch_listen_failed selector=\(sel) status=\(st)") }
        }
    }

    /// A plug-in moves the list and then the default; one look once both have.
    func changed() {
        settle?.cancel()
        let w = DispatchWorkItem { [weak self] in self?.report() }
        settle = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6, execute: w)
    }

    private func inputs() -> [String] {
        var names = recorderInputDevices().map { $0.name }
        for n in testExtra where !names.contains(n) { names.append(n) }
        return names
    }

    private func defaultName() -> String {
        if let t = testDefault { return t }
        var a = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultInputDevice, mScope: kAudioObjectPropertyScopeGlobal,
                                           mElement: kAudioObjectPropertyElementMain)
        var id = AudioDeviceID(0)
        var n = UInt32(MemoryLayout<AudioDeviceID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &n, &id) == noErr else { return "" }
        return recorderInputDevices().first { $0.id == id }?.name ?? ""
    }

    private func report() {
        let now = inputs(), def = defaultName(), wasDefault = lastDefault
        let before = known ?? now
        known = now
        lastDefault = def
        let added = now.filter { !before.contains($0) }, removed = before.filter { !now.contains($0) }
        guard !added.isEmpty || !removed.isEmpty else { return }
        let c = (NSApp.delegate as? AppDelegate)?.keyPage
        dlog("verdict=mic_changed added=\(added.joined(separator: ",")) removed=\(removed.joined(separator: ",")) default=\(def) told=\(c?.viewHash ?? "none")")
        guard let c = c, let data = try? JSONSerialization.data(withJSONObject: [
            "added": added, "removed": removed, "inputs": now, "default": def, "was_default": wasDefault]),
              let json = String(data: data, encoding: .utf8) else { return }
        c.webView.evaluateJavaScript("typeof window._dictMicsChanged === 'function' && window._dictMicsChanged(\(json))", completionHandler: nil)
    }
}
