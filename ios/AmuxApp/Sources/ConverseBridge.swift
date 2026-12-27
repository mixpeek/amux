// The iOS app's side of the Converse tab: a voice conversation with a worker
// that keeps going with the screen locked (owner, 2026-12-10: "I should be
// able to turn my phone off and continue having the conversation").
//
// WHY NATIVE. The page talks to OpenAI Realtime over WebRTC with the
// microphone from getUserMedia. iOS suspends a WKWebView's web content when
// the app is hidden or the phone locks, and the capture track ends with it,
// so the page's call cannot survive a lock. Here the app holds an
// AVAudioSession (.playAndRecord, .voiceChat) under its `audio` background
// mode, which keeps the process, the microphone and the socket alive.
//
// THE SAME CONVERSATION. The server mints the same short-lived client secret
// (POST /api/converse/{worker}/realtime-session, transport websocket), with
// the worker's instructions and amux's tools inside it. Tool calls go to the
// same route the page uses (POST /api/converse/{worker}/tool), which runs them
// as the worker. The log is saved to /api/converse/{worker}/conversations as
// it goes, so it is there even if the page never wakes.
//
// Barge-in, transcripts and tool dedupe live in ConverseCore.swift (tested);
// this file is transport, audio and the lock screen.

import AVFoundation
import MediaPlayer
import Network
import UIKit
import WebKit
import os

private let cvLog = Logger(subsystem: "io.amux.app", category: "converse")

final class ConverseBridge: NSObject {
    static let shared = ConverseBridge()
    weak var webView: WKWebView?

    // Everything below is touched on `q` unless noted.
    private let q = DispatchQueue(label: "io.amux.converse")
    private var core: ConverseCore?
    private var worker = ""
    private var conversationId = ""
    private var server: URL?
    private var token: String?
    private var socket: URLSessionWebSocketTask?
    private var socketGen = 0
    private var active = false
    /// A call holds the audio session; dictation's release leaves it alone.
    var isActive: Bool { active }
    private var lastError = ""
    private var rev = 0
    private var saveScheduled = false
    private var reconnectTries = 0
    private var reconnecting = false
    /// Why the last reconnect happened, pushed to the page so it reaches the
    /// call's log and the server (the reason used to live only in os_log).
    private var reconnectWhy = ""
    /// True once the open socket has delivered its first server event. Only
    /// then is the connection proven and the retry count reset.
    private var socketProven = false
    private var pathMonitor: NWPathMonitor?
    private var lastPathKey = ""
    private var pushTimer: Timer?   // main thread
    /// Every 5 s on `q` while a call runs, in the background too: the idle
    /// check, and every third tick the worker's live context.
    private var tick: DispatchSourceTimer?
    private var tickCount = 0
    private var ctxStable: [String: String]?
    private var ctxBusy = false
    private var observersInstalled = false

    // Audio (touched on `q`, the engine calls back on its own threads).
    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    private let pcmFormat = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 24000, channels: 1, interleaved: true)!
    private let playFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 24000, channels: 1, interleaved: false)!
    private var converter: AVAudioConverter?
    private var micPending = Data()
    private var playGen = 0
    private var playItem = ""
    private var playedFrames = 0
    private var queuedBuffers = 0
    private var engineAttached = false

    private final class TrustAll: NSObject, URLSessionDelegate {
        func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                        completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
            if let trust = challenge.protectionSpace.serverTrust {
                completionHandler(.useCredential, URLCredential(trust: trust))
            } else {
                completionHandler(.performDefaultHandling, nil)
            }
        }
    }
    /// The amux server only (its certificate is self-signed). OpenAI's socket
    /// uses the default session and normal certificate checks.
    private lazy var amuxSession = URLSession(configuration: .default, delegate: TrustAll(), delegateQueue: nil)
    private let openaiSession = URLSession(configuration: .default)

    // MARK: page side

    func setUp(webView: WKWebView) {
        self.webView = webView
        guard !observersInstalled else { return }
        observersInstalled = true
        let nc = NotificationCenter.default
        nc.addObserver(forName: UIApplication.didBecomeActiveNotification, object: nil, queue: .main) { [weak self] _ in
            self?.syncPushTimer(); self?.push()
        }
        nc.addObserver(forName: UIApplication.willResignActiveNotification, object: nil, queue: .main) { [weak self] _ in self?.syncPushTimer() }
        nc.addObserver(forName: AVAudioSession.interruptionNotification, object: nil, queue: nil) { [weak self] n in
            let raw = n.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            let began = raw.flatMap(AVAudioSession.InterruptionType.init) == .began
            self?.q.async { self?.interrupted(began) }
        }
        nc.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil) { [weak self] _ in
            // A route change (headphones, Bluetooth, a call ending) can stop the
            // engine; start it again on the new route.
            self?.q.async { self?.restartAudio(reason: "configuration_change") }
        }
    }

    func handle(_ body: [String: Any]) {
        let op = body["op"] as? String ?? "status"
        switch op {
        case "start":
            let w = (body["worker"] as? String ?? "").trimmingCharacters(in: .whitespaces)
            var id = body["conversation_id"] as? String ?? ""
            if !Self.validId(id) { id = "cvn-" + UUID().uuidString.replacingOccurrences(of: "-", with: "").prefix(20).lowercased() }
            let origin = webView?.url.flatMap(Self.origin) ?? AmuxStore.serverURL
            borrowToken { [weak self] t in self?.q.async { self?.start(worker: w, id: id, server: origin, token: t) } }
        case "stop": q.async { self.stop(reason: "page") }
        case "mute": q.async { self.setMuted(true) }
        case "unmute": q.async { self.setMuted(false) }
        case "say":
            // The owner typed to the voice: a user turn and a reply.
            let text = String((body["text"] as? String ?? "").prefix(8000))
            q.async {
                guard self.active, let core = self.core else { return }
                self.apply(core.typed(text))
                cvLog.info("converse_native verdict=typed chars=\(text.count, privacy: .public)")
                self.push()
            }
        case "inject":
            // A live update from the page (the worker's state changed): a
            // system item that asks for no reply.
            let text = String((body["text"] as? String ?? "").prefix(4000))
            guard !text.isEmpty else { break }
            q.async {
                self.send([
                    "type": "conversation.item.create",
                    "item": [
                        "type": "message", "role": "system",
                        "content": [["type": "input_text", "text": text] as [String: AnyHashable]] as [AnyHashable],
                    ] as [String: AnyHashable],
                ])
                cvLog.info("converse_native verdict=context_injected chars=\(text.count, privacy: .public)")
            }
        default: break
        }
        push()
    }

    static func validId(_ s: String) -> Bool {
        (6...64).contains(s.count) && s.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-" || $0 == "_") }
    }

    static func origin(_ u: URL) -> URL? {
        guard let scheme = u.scheme, let host = u.host else { return nil }
        var c = URLComponents()
        c.scheme = scheme; c.host = host; c.port = u.port
        return c.url
    }

    private func borrowToken(_ go: @escaping (String?) -> Void) {
        DispatchQueue.main.async {
            guard let wv = self.webView else { go(nil); return }
            wv.evaluateJavaScript("window._AMUX_AUTH_TOKEN || ''") { v, _ in
                go((v as? String).flatMap { $0.isEmpty ? nil : $0 })
            }
        }
    }

    // MARK: lifecycle

    private func start(worker w: String, id: String, server s: URL?, token t: String?) {
        if active { stop(reason: "restart") }
        guard PermissionKind.microphone.allowed() else {
            lastError = "the microphone is off for Amux: turn it on in the app's Settings > Permissions"
            push(); return
        }
        guard !w.isEmpty, let s else {
            lastError = "no worker or no server"
            push(); return
        }
        worker = w; conversationId = id; server = s; token = t
        core = ConverseCore()
        active = true; rev = 0; reconnectTries = 0; lastError = ""; reconnectWhy = ""
        cvLog.info("converse_native verdict=start worker=\(w, privacy: .public) id=\(id, privacy: .public)")
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playAndRecord, mode: .voiceChat, options: [.allowBluetooth, .defaultToSpeaker])
            try session.setActive(true)
        } catch {
            fail("the audio session: " + error.localizedDescription); return
        }
        startAudio()
        startPathMonitor()
        setUpRemoteCommands()
        connect(resume: "")
        syncPushTimer()
        startTick()
    }

    private func stop(reason: String) {
        guard active else { return }
        active = false
        cvLog.info("converse_native verdict=stop reason=\(reason, privacy: .public) worker=\(self.worker, privacy: .public)")
        socketGen += 1
        socket?.cancel(with: .normalClosure, reason: nil)
        socket = nil
        stopAudio()
        pathMonitor?.cancel(); pathMonitor = nil
        tick?.cancel(); tick = nil
        save(final: true)
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        DispatchQueue.main.async {
            MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
            self.tearDownRemoteCommands()
        }
        syncPushTimer()
        push(state: "Ended")
    }

    private func fail(_ msg: String) {
        lastError = msg
        cvLog.error("converse_native verdict=error worker=\(self.worker, privacy: .public) error=\(msg, privacy: .public)")
        core?.note("Error: " + msg)
        stop(reason: "error")
        push(state: "Error")
    }

    private func setMuted(_ m: Bool) {
        guard let core else { return }
        core.muted = m
        if m { micPending.removeAll() }
        updateNowPlaying()
        push()
    }

    // MARK: mint + socket

    private func request(_ path: String, method: String = "POST", json: Any?) -> URLRequest? {
        guard let server, let url = URL(string: path, relativeTo: server) else { return nil }
        var r = URLRequest(url: url)
        r.httpMethod = method
        r.timeoutInterval = 200
        if let token { r.setValue("Bearer " + token, forHTTPHeaderField: "Authorization") }
        if let json, let body = try? JSONSerialization.data(withJSONObject: json) {
            r.httpBody = body
            r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        return r
    }

    private func workerPath(_ rest: String) -> String {
        let w = worker.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? worker
        return "/api/converse/\(w)/\(rest)"
    }

    private func connect(resume: String) {
        guard active else { return }
        push(state: reconnecting ? "Reconnecting" : "Connecting")
        var body: [String: Any] = ["transport": "websocket"]
        if !resume.isEmpty { body["resume"] = resume }
        guard let req = request(workerPath("realtime-session"), json: body) else { fail("bad server URL"); return }
        amuxSession.dataTask(with: req) { [weak self] data, resp, err in
            guard let self else { return }
            self.q.async {
                let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
                let d = data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
                guard self.active else { return }
                guard err == nil, (200..<300).contains(code), let secret = d["client_secret"] as? String,
                      let ws = (d["ws_url"] as? String).flatMap(URL.init(string:)) else {
                    let why = err?.localizedDescription ?? (d["reason"] as? String) ?? "HTTP \(code)"
                    self.retryOrFail("mint: " + why)
                    return
                }
                if let m = d["idle_minutes"] as? Double, let core = self.core {
                    core.idleLimitMs = max(0, Int(m * 60_000))
                }
                self.open(ws: ws, secret: secret)
            }
        }.resume()
    }

    private func open(ws: URL, secret: String) {
        var r = URLRequest(url: ws)
        r.setValue("Bearer " + secret, forHTTPHeaderField: "Authorization")
        socketGen += 1
        let gen = socketGen
        let task = openaiSession.webSocketTask(with: r)
        task.maximumMessageSize = 16 * 1024 * 1024
        socket = task
        task.resume()
        receive(task, gen: gen)
        // URLSessionWebSocketTask has no open callback; the first send is
        // queued until the handshake completes.
        apply(core?.opened() ?? [])
        // NOT CONNECTED YET. URLSessionWebSocketTask has no open callback, so a
        // socket whose handshake OpenAI refuses fails on its first receive.
        // Resetting the retry count here made that loop forever: a fresh key
        // minted every few seconds, no audio, and no error (owner's iPhone,
        // 2026-12-22, every call audio_in_ms=0). The count resets on the first
        // server event instead (receive).
        socketProven = false
        cvLog.info("converse_native verdict=socket_opened worker=\(self.worker, privacy: .public) try=\(self.reconnectTries)")
    }

    private func receive(_ task: URLSessionWebSocketTask, gen: Int) {
        task.receive { [weak self] result in
            guard let self else { return }
            self.q.async {
                guard gen == self.socketGen, self.active else { return }
                switch result {
                case .failure(let e):
                    self.retryOrFail("socket: " + e.localizedDescription)
                case .success(let msg):
                    var data: Data?
                    switch msg {
                    case .string(let s): data = s.data(using: .utf8)
                    case .data(let d): data = d
                    @unknown default: data = nil
                    }
                    if !self.socketProven {
                        self.socketProven = true
                        self.reconnecting = false
                        self.reconnectTries = 0
                        cvLog.info("converse_native verdict=connected worker=\(self.worker, privacy: .public)")
                        self.push()
                    }
                    if let data, let ev = try? JSONSerialization.jsonObject(with: data) as? [String: Any], let core = self.core {
                        self.apply(core.handle(ev, playedMs: self.playedFrames / 24))
                    }
                    self.receive(task, gen: gen)
                }
            }
        }
    }

    private func retryOrFail(_ why: String) {
        guard active else { return }
        socketGen += 1
        socket?.cancel(with: .goingAway, reason: nil)
        socket = nil
        reconnectTries += 1
        reconnectWhy = why
        cvLog.warning("converse_native verdict=reconnect try=\(self.reconnectTries) worker=\(self.worker, privacy: .public) why=\(why, privacy: .public)")
        core?.note("Reconnecting (try \(reconnectTries) of 5): " + why)
        if reconnectTries > 5 { fail(why); return }
        reconnecting = true
        push(state: "Reconnecting")
        let delay = min(16.0, pow(2.0, Double(reconnectTries - 1)))
        q.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self, self.active, self.socket == nil else { return }
            self.connect(resume: ConverseCore.resumeText(self.core?.turns ?? []))
        }
    }

    private func send(_ ev: [String: AnyHashable]) {
        guard let socket, let data = try? JSONSerialization.data(withJSONObject: ev),
              let s = String(data: data, encoding: .utf8) else { return }
        socket.send(.string(s)) { err in
            if let err { cvLog.error("converse_native verdict=send_failed error=\(err.localizedDescription, privacy: .public)") }
        }
    }

    private func apply(_ actions: [ConverseAction]) {
        var stateChanged = false
        var fatal: String?
        for a in actions {
            switch a {
            case .send(let ev): send(ev)
            case .stopPlayback: flushPlayback()
            case .play(let item, let pcm): play(item: item, pcm: pcm)
            case .callTool(let id, let name, let args): callTool(id: id, name: name, args: args)
            case .save: scheduleSave()
            case .state: stateChanged = true
            case .error(let m):
                lastError = m
                cvLog.error("converse_native verdict=realtime_error error=\(m, privacy: .public)")
                stateChanged = true
            case .fatal(let m):
                fatal = m
            }
        }
        if let fatal {
            cvLog.error("converse_native verdict=realtime_fatal worker=\(self.worker, privacy: .public) error=\(fatal, privacy: .public)")
            fail(fatal)
            return
        }
        if stateChanged { updateNowPlaying(); push() }
    }

    // MARK: tools

    private func callTool(id: String, name: String, args: String) {
        let body: [String: Any] = ["name": name, "arguments": args, "call_id": id, "conversation_id": conversationId]
        guard let req = request(workerPath("tool"), json: body) else { return }
        cvLog.info("converse_native verdict=tool_call tool=\(name, privacy: .public) worker=\(self.worker, privacy: .public)")
        amuxSession.dataTask(with: req) { [weak self] data, resp, err in
            guard let self else { return }
            self.q.async {
                guard self.active, let core = self.core else { return }
                let d = data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
                var out = d["output"] as? String ?? ""
                if out.isEmpty {
                    let why = err?.localizedDescription ?? (d["error"] as? String) ?? "HTTP \((resp as? HTTPURLResponse)?.statusCode ?? 0)"
                    out = "{\"error\":\(Self.jsonString(why))}"
                }
                self.apply(core.toolResult(callId: id, name: name, output: out))
            }
        }.resume()
    }

    static func jsonString(_ s: String) -> String {
        (try? JSONSerialization.data(withJSONObject: [s])).flatMap { String(data: $0, encoding: .utf8) }
            .map { String($0.dropFirst().dropLast()) } ?? "\"\""
    }

    // MARK: log

    private func scheduleSave() {
        guard !saveScheduled else { return }
        saveScheduled = true
        q.asyncAfter(deadline: .now() + 2) { [weak self] in
            self?.saveScheduled = false
            self?.save(final: false)
        }
    }

    private func save(final: Bool) {
        guard let core, !conversationId.isEmpty else { return }
        rev += 1
        let rec = core.record(id: conversationId, rev: rev, ended: final ? Date() : nil)
        guard let req = request(workerPath("conversations"), json: rec) else { return }
        let bg = final ? beginBackgroundTask() : .invalid
        amuxSession.dataTask(with: req) { _, resp, err in
            let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
            if err != nil || !(200..<300).contains(code) {
                cvLog.error("converse_native verdict=save_failed status=\(code) error=\(err?.localizedDescription ?? "", privacy: .public)")
            }
            if bg != .invalid { DispatchQueue.main.async { UIApplication.shared.endBackgroundTask(bg) } }
        }.resume()
    }

    private func beginBackgroundTask() -> UIBackgroundTaskIdentifier {
        var id: UIBackgroundTaskIdentifier = .invalid
        DispatchQueue.main.sync {
            id = UIApplication.shared.beginBackgroundTask(withName: "converse-save") {
                UIApplication.shared.endBackgroundTask(id)
            }
        }
        return id
    }

    // MARK: audio

    private func startAudio() {
        let input = engine.inputNode
        do {
            // Echo cancellation: the worker's voice from the speaker must not
            // reach the model as the owner talking (it would barge in on itself).
            try input.setVoiceProcessingEnabled(true)
        } catch {
            cvLog.warning("converse_native verdict=voice_processing_unavailable error=\(error.localizedDescription, privacy: .public)")
        }
        if !engineAttached {
            engine.attach(player)
            engine.connect(player, to: engine.mainMixerNode, format: playFormat)
            engineAttached = true
        }
        let inFormat = input.outputFormat(forBus: 0)
        converter = AVAudioConverter(from: inFormat, to: pcmFormat)
        input.removeTap(onBus: 0)
        input.installTap(onBus: 0, bufferSize: 2400, format: inFormat) { [weak self] buf, _ in
            self?.mic(buf)
        }
        do {
            engine.prepare()
            try engine.start()
            player.play()
        } catch {
            fail("the microphone: " + error.localizedDescription)
            return
        }
        // Voice processing can leave a call on the earpiece, where it is too
        // quiet to hear held away from the ear; .defaultToSpeaker is not
        // always kept. Put it on the speaker unless a headset is in use.
        let session = AVAudioSession.sharedInstance()
        if session.currentRoute.outputs.contains(where: { $0.portType == .builtInReceiver }) {
            do { try session.overrideOutputAudioPort(.speaker) } catch {
                cvLog.warning("converse_native verdict=speaker_override_failed error=\(error.localizedDescription, privacy: .public)")
            }
        }
        cvLog.info("converse_native verdict=audio_started route=\(Self.routeName(), privacy: .public) running=\(self.engine.isRunning)")
    }

    static func routeName() -> String {
        AVAudioSession.sharedInstance().currentRoute.outputs.map { $0.portType.rawValue }.joined(separator: "+")
    }

    private func stopAudio() {
        engine.inputNode.removeTap(onBus: 0)
        flushPlayback()
        engine.stop()
    }

    private func restartAudio(reason: String) {
        guard active, !engine.isRunning else { return }
        cvLog.info("converse_native verdict=audio_restart reason=\(reason, privacy: .public)")
        startAudio()
    }

    private func interrupted(_ began: Bool) {
        guard active else { return }
        cvLog.info("converse_native verdict=interruption began=\(began)")
        if began {
            flushPlayback()
            core?.note("Interrupted by the phone (a call or Siri).")
        } else {
            try? AVAudioSession.sharedInstance().setActive(true)
            restartAudio(reason: "interruption_ended")
        }
        push()
    }

    /// Mic buffer -> 24 kHz pcm16 mono, sent in ~100 ms chunks.
    private func mic(_ buf: AVAudioPCMBuffer) {
        guard let converter else { return }
        let ratio = pcmFormat.sampleRate / buf.format.sampleRate
        let cap = AVAudioFrameCount(Double(buf.frameLength) * ratio + 64)
        guard let out = AVAudioPCMBuffer(pcmFormat: pcmFormat, frameCapacity: cap) else { return }
        var given = false
        var err: NSError?
        converter.convert(to: out, error: &err) { _, status in
            if given { status.pointee = .noDataNow; return nil }
            given = true
            status.pointee = .haveData
            return buf
        }
        guard err == nil, out.frameLength > 0, let ch = out.int16ChannelData else { return }
        let data = Data(bytes: ch[0], count: Int(out.frameLength) * 2)
        q.async {
            guard self.active, let core = self.core, !core.muted else { return }
            self.micPending.append(data)
            if self.micPending.count >= 4800 {   // 100 ms at 24 kHz pcm16
                if let ev = core.audioChunk(self.micPending) { self.send(ev) }
                self.micPending.removeAll(keepingCapacity: true)
            }
        }
    }

    private func play(item: String, pcm: Data) {
        if item != playItem { playItem = item; playedFrames = 0 }
        let frames = pcm.count / 2
        guard frames > 0, let buf = AVAudioPCMBuffer(pcmFormat: playFormat, frameCapacity: AVAudioFrameCount(frames)),
              let dst = buf.floatChannelData?[0] else { return }
        buf.frameLength = AVAudioFrameCount(frames)
        pcm.withUnsafeBytes { raw in
            let src = raw.bindMemory(to: Int16.self)
            for i in 0..<frames { dst[i] = Float(Int16(littleEndian: src[i])) / 32768 }
        }
        let gen = playGen
        queuedBuffers += 1
        // The engine can be stopped under a running call (the web view taking
        // the audio session, a route change whose notification came before the
        // engine reported stopped). Scheduling onto a stopped engine plays
        // nothing and says nothing (owner, 2026-12-20: "I have to press start
        // then mute unmute to hear them"), so start it again here.
        if !engine.isRunning {
            cvLog.warning("converse_native verdict=play_engine_stopped route=\(Self.routeName(), privacy: .public)")
            startAudio()
        }
        if !player.isPlaying { player.play() }
        player.scheduleBuffer(buf, completionCallbackType: .dataPlayedBack) { [weak self] _ in
            guard let self else { return }
            self.q.async {
                guard gen == self.playGen else { return }
                self.playedFrames += frames
                self.queuedBuffers = max(0, self.queuedBuffers - 1)
                if self.queuedBuffers == 0, let core = self.core { self.apply(core.playbackDrained()) }
            }
        }
    }

    private func flushPlayback() {
        playGen += 1
        queuedBuffers = 0
        player.stop()   // drops every scheduled buffer
        if engine.isRunning { player.play() }
    }

    // MARK: network changes

    private func startPathMonitor() {
        let m = NWPathMonitor()
        lastPathKey = ""
        m.pathUpdateHandler = { [weak self] path in
            // Status and Wi-Fi vs cellular only. Keying on every interface name
            // made a VPN tunnel coming and going, or a reordered list, count as
            // a network change and open a new socket each time.
            let key = "\(path.status)|wifi=\(path.usesInterfaceType(.wifi))|cell=\(path.usesInterfaceType(.cellular))"
            self?.q.async {
                guard let self, self.active else { return }
                let changed = !self.lastPathKey.isEmpty && key != self.lastPathKey
                self.lastPathKey = key
                // Wi-Fi to cellular (or back) kills the socket silently; open a
                // new one now rather than waiting for a send to fail.
                // The retry count is not reset here: a socket OpenAI refuses
                // would otherwise retry forever across network blips.
                if changed, path.status == .satisfied, !self.reconnecting {
                    self.retryOrFail("network changed")
                }
            }
        }
        m.start(queue: q)
        pathMonitor = m
    }

    // MARK: lock screen

    private var remoteTargets: [(MPRemoteCommand, Any)] = []   // main thread

    private func setUpRemoteCommands() {
        DispatchQueue.main.async {
            self.tearDownRemoteCommands()
            let c = MPRemoteCommandCenter.shared()
            let toggle: (MPRemoteCommandEvent) -> MPRemoteCommandHandlerStatus = { [weak self] _ in
                self?.q.async { self?.setMuted(!(self?.core?.muted ?? false)) }
                return .success
            }
            let pause: (MPRemoteCommandEvent) -> MPRemoteCommandHandlerStatus = { [weak self] _ in
                self?.q.async { self?.setMuted(true) }; return .success
            }
            let play: (MPRemoteCommandEvent) -> MPRemoteCommandHandlerStatus = { [weak self] _ in
                self?.q.async { self?.setMuted(false) }; return .success
            }
            let end: (MPRemoteCommandEvent) -> MPRemoteCommandHandlerStatus = { [weak self] _ in
                self?.q.async { self?.stop(reason: "lock_screen") }; return .success
            }
            for (cmd, h) in [(c.togglePlayPauseCommand, toggle), (c.pauseCommand, pause), (c.playCommand, play), (c.stopCommand, end)] {
                cmd.isEnabled = true
                self.remoteTargets.append((cmd, cmd.addTarget(handler: h)))
            }
            UIApplication.shared.beginReceivingRemoteControlEvents()
        }
        updateNowPlaying()
    }

    private func tearDownRemoteCommands() {
        for (cmd, t) in remoteTargets { cmd.removeTarget(t) }
        remoteTargets = []
    }

    private func updateNowPlaying() {
        let title = "Talking with \(worker)"
        let state = core?.state ?? "Ended"
        let muted = core?.muted ?? false
        let started = core?.startedAt ?? Date()
        DispatchQueue.main.async {
            guard self.active || state == "Ended" else { return }
            MPNowPlayingInfoCenter.default().nowPlayingInfo = [
                MPMediaItemPropertyTitle: title,
                MPMediaItemPropertyArtist: "amux Converse: " + state,
                MPNowPlayingInfoPropertyElapsedPlaybackTime: Date().timeIntervalSince(started),
                MPNowPlayingInfoPropertyPlaybackRate: muted ? 0.0 : 1.0,
                MPNowPlayingInfoPropertyIsLiveStream: true,
            ]
        }
    }

    // MARK: status to the page

    // MARK: idle end + live context

    private func startTick() {
        tick?.cancel()
        tickCount = 0
        ctxStable = nil
        let t = DispatchSource.makeTimerSource(queue: q)
        t.schedule(deadline: .now() + 5, repeating: 5, leeway: .seconds(1))
        t.setEventHandler { [weak self] in self?.onTick() }
        t.resume()
        tick = t
        pollContext()
    }

    private func onTick() {
        guard active, let core else { return }
        tickCount += 1
        if core.idleExpired(now: core.elapsedMs) {
            let mins = Double(core.idleLimitMs) / 60_000
            core.note(String(format: "Ended after %g minutes with no one talking (auto end; change it in Voice settings)", mins))
            cvLog.info("converse_native verdict=idle_ended worker=\(self.worker, privacy: .public) idle_minutes=\(mins, privacy: .public)")
            stop(reason: "idle")
            return
        }
        if tickCount % 3 == 0 { pollContext() }
    }

    /// Read the worker's state; tell the model only what changed.
    private func pollContext() {
        guard active, !ctxBusy, let req = request(workerPath("context"), method: "GET", json: nil) else { return }
        ctxBusy = true
        amuxSession.dataTask(with: req) { [weak self] data, resp, _ in
            guard let self else { return }
            self.q.async {
                self.ctxBusy = false
                let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
                guard self.active, (200..<300).contains(code),
                      let d = data.flatMap({ try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }),
                      let stable = d["stable"] as? [String: String], let facts = d["facts"] as? [String: String] else {
                    if code != 0 { cvLog.error("converse_native verdict=context_failed status=\(code, privacy: .public)") }
                    return
                }
                let changed = ConverseCore.changedFacts(old: self.ctxStable, new: stable)
                self.ctxStable = stable
                guard !changed.isEmpty else { return }
                let stamp = DateFormatter.localizedString(from: Date(), dateStyle: .none, timeStyle: .medium)
                let text = "[live update \(stamp)] " + changed.compactMap { facts[$0] }.joined(separator: "\n")
                self.send(ConverseCore.contextItem(text))
                self.core?.note("Told the voice what changed: " + changed.joined(separator: ", "))
                cvLog.info("converse_native verdict=context_pushed keys=\(changed.joined(separator: ","), privacy: .public)")
            }
        }.resume()
    }

    private func status(state override: String? = nil) -> [String: Any] {
        let turns = (core?.turns ?? []).suffix(20).map(\.json)
        return [
            "active": active,
            "state": override ?? (active ? (reconnecting ? "Reconnecting" : (core?.state ?? "Connecting")) : "Ended"),
            "muted": core?.muted ?? false,
            "worker": worker,
            "conversation_id": conversationId,
            "turns": Array(turns),
            "error": lastError,
            "reconnect_tries": reconnectTries,
            "reconnect_why": reconnectWhy,
            // What this build does itself, so the page does not do it twice.
            "caps": ["context", "idle", "say"],
        ]
    }

    private func push(state: String? = nil) {
        let doPush = { (st: [String: Any]) in
            DispatchQueue.main.async {
                guard let wv = self.webView,
                      let data = try? JSONSerialization.data(withJSONObject: st),
                      let json = String(data: data, encoding: .utf8) else { return }
                wv.evaluateJavaScript("window._nativeConverseStatus && window._nativeConverseStatus(\(json)); 0", completionHandler: nil)
            }
        }
        if DispatchQueue.getSpecific(key: Self.qKey) != nil {
            doPush(status(state: state))
        } else {
            q.async { doPush(self.status(state: state)) }
        }
    }
    private static let qKey = DispatchSpecificKey<Bool>()
    override init() {
        super.init()
        q.setSpecific(key: Self.qKey, value: true)
    }

    private func syncPushTimer() {
        DispatchQueue.main.async {
            let want = self.active && UIApplication.shared.applicationState == .active
            if want, self.pushTimer == nil {
                let t = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in self?.push() }
                t.tolerance = 0.3
                RunLoop.main.add(t, forMode: .common)
                self.pushTimer = t
            } else if !want, let t = self.pushTimer {
                t.invalidate()
                self.pushTimer = nil
            }
        }
    }
}
