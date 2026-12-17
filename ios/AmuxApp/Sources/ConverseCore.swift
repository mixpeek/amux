// The native Converse conversation's logic, with no audio and no socket
// (ConverseBridge.swift owns those). Owner, 2026-12-10: "I should be able to
// turn my phone off and continue having the conversation."
//
// A page's WebRTC call stops when iOS suspends the web content (app hidden,
// screen locked), so on the phone the conversation runs here, under the app's
// `audio` background mode, over the OpenAI Realtime WebSocket with the same
// server-minted client secret the page uses. Over a WebSocket the CLIENT owns
// barge-in: the server cancels the response (interrupt_response), and this
// side stops playback and truncates the assistant item to what was actually
// heard, so the model's memory matches the person's.
//
// Everything here is a pure function of the events fed in, which is what
// ConverseCoreTests drives.

import Foundation

/// What the transport must do after an event.
enum ConverseAction: Equatable {
    /// Send this JSON event on the socket.
    case send([String: AnyHashable])
    /// Stop the player now and drop every queued buffer.
    case stopPlayback
    /// Queue decoded pcm16 24 kHz mono audio for this assistant item.
    case play(itemId: String, pcm: Data)
    /// Ask amux to run a tool as the worker (POST /api/converse/{w}/tool).
    case callTool(callId: String, name: String, arguments: String)
    /// Persist the conversation log (a finished turn, a tool call).
    case save
    /// The visible state changed.
    case state(String)
    /// A server error worth showing.
    case error(String)
}

struct ConverseTurn: Equatable {
    var role: String   // user | worker | system
    var text: String
    var tMs: Int
    /// The Realtime item a worker turn is built from (not stored).
    var key: String = ""

    /// Typed during the call rather than said; the server keeps typed lines
    /// out of Dictation history.
    var typed = false

    var json: [String: Any] {
        var d: [String: Any] = ["role": role, "text": text, "t_ms": tMs]
        if typed { d["typed"] = true }
        return d
    }
}

final class ConverseCore {
    /// The session format sent once after the socket opens. Everything else
    /// (instructions, tools, server VAD with interrupt_response, transcription)
    /// is already inside the minted client secret.
    static let sessionUpdate: [String: AnyHashable] = [
        "type": "session.update",
        "session": [
            "type": "realtime",
            "audio": [
                "input": ["format": ["type": "audio/pcm", "rate": 24000] as [String: AnyHashable]] as [String: AnyHashable],
                "output": ["format": ["type": "audio/pcm", "rate": 24000] as [String: AnyHashable]] as [String: AnyHashable],
            ] as [String: AnyHashable],
        ] as [String: AnyHashable],
    ]

    /// Server events that mean someone is talking or something is happening.
    static let activityEvents: Set<String> = [
        "input_audio_buffer.speech_started", "input_audio_buffer.speech_stopped",
        "conversation.item.input_audio_transcription.completed", "response.created",
        "response.output_audio.delta", "response.output_audio_transcript.delta",
        "response.function_call_arguments.done", "response.done",
    ]

    /// Resume context handed to a re-mint after a reconnect, bounded.
    static let resumeMaxChars = 4000

    private(set) var turns: [ConverseTurn] = []
    private(set) var state = "Connecting"
    private(set) var toolCalls = 0
    private(set) var responses = 0
    var muted = false {
        didSet { setState(muted ? "Muted" : (playing ? "Speaking" : "Listening")) }
    }

    let startedAt: Date
    private var seenCalls = Set<String>()
    /// Tool calls the model is still waiting on. Parallel calls (owner, 12-11:
    /// several channels of the worker at once) each hand back their output,
    /// and the model is asked to go on once, after the last one.
    private(set) var openCalls = Set<String>()
    private var responseActive = false
    /// The assistant audio item currently being heard, and whether audio is
    /// still queued or playing for it.
    private(set) var playingItem: String?
    private(set) var playing = false
    private var userTurnT: [String: Int] = [:]
    private var pendingActions: [ConverseAction] = []

    init(startedAt: Date = Date()) { self.startedAt = startedAt }

    // MARK: idle auto end (owner, 2026-12-13: "the microphone shouldn't stay
    // on forever"; a per-worker idle timeout, default 5 minutes, 0 = never).

    /// End the call after this long with no speech either way, nothing
    /// playing and no tool running. 0: never. Set from the mint's `idle_minutes`.
    var idleLimitMs = 0
    private(set) var lastActivityMs = 0

    func touch(_ t: Int) { lastActivityMs = max(lastActivityMs, t) }

    /// Whether the call has sat idle past its limit. Anything still in flight
    /// (a reply, audio playing, a tool) counts as activity.
    func idleExpired(now t: Int) -> Bool {
        guard idleLimitMs > 0 else { return false }
        if playing || responseActive || !openCalls.isEmpty {
            touch(t)
            return false
        }
        return t - lastActivityMs >= idleLimitMs
    }

    /// Text the owner typed: a user turn, then a reply.
    func typed(_ text: String, now tMs: Int? = nil) -> [ConverseAction] {
        let s = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !s.isEmpty else { return [] }
        let t = tMs ?? elapsedMs
        touch(t)
        turns.append(ConverseTurn(role: "user", text: s, tMs: t, typed: true))
        return [
            .send([
                "type": "conversation.item.create",
                "item": [
                    "type": "message", "role": "user",
                    "content": [["type": "input_text", "text": s] as [String: AnyHashable]] as [AnyHashable],
                ] as [String: AnyHashable],
            ]),
            .send(["type": "response.create"]),
            .save,
        ]
    }

    /// A live update about the worker: a system item that asks for no reply.
    static func contextItem(_ text: String) -> [String: AnyHashable] {
        [
            "type": "conversation.item.create",
            "item": [
                "type": "message", "role": "system",
                "content": [["type": "input_text", "text": String(text.prefix(4000))] as [String: AnyHashable]] as [AnyHashable],
            ] as [String: AnyHashable],
        ]
    }

    /// Which facts changed between two `/context` reads (`stable` maps, ages
    /// removed), skipping the ones that never change mid-call.
    static func changedFacts(old: [String: String]?, new: [String: String]) -> [String] {
        guard let old else { return [] }
        return new.keys.sorted().filter { $0 != "worker" && $0 != "does" && new[$0] != old[$0] }
    }

    var elapsedMs: Int { max(0, Int(Date().timeIntervalSince(startedAt) * 1000)) }

    private func setState(_ s: String) {
        guard s != state else { return }
        state = s
        pendingActions.append(.state(s))
    }

    /// The socket opened: send the session format.
    func opened() -> [ConverseAction] {
        setState(muted ? "Muted" : "Listening")
        var out: [ConverseAction] = [.send(Self.sessionUpdate)]
        out.append(contentsOf: drain())
        return out
    }

    private func drain() -> [ConverseAction] {
        let a = pendingActions
        pendingActions = []
        return a
    }

    /// The audio side reports playback finished for everything queued.
    func playbackDrained() -> [ConverseAction] {
        playing = false
        playingItem = nil
        setState(muted ? "Muted" : "Listening")
        return drain()
    }

    /// One decoded server event. `playedMs` is how much of the current
    /// assistant item the person has actually heard (from the player).
    func handle(_ ev: [String: Any], playedMs: Int = 0, now tMs: Int? = nil) -> [ConverseAction] {
        let t = tMs ?? elapsedMs
        var out: [ConverseAction] = []
        let type = ev["type"] as? String ?? ""
        if Self.activityEvents.contains(type) { touch(t) }
        switch type {
        case "input_audio_buffer.speech_started":
            if let item = ev["item_id"] as? String { userTurnT[item] = t }
            if playing, let item = playingItem {
                // Barge-in: silence now, then tell the model what was heard.
                out.append(.stopPlayback)
                out.append(.send([
                    "type": "conversation.item.truncate",
                    "item_id": item,
                    "content_index": 0,
                    "audio_end_ms": max(0, playedMs),
                ]))
                playing = false
                playingItem = nil
            }
            setState("Listening")
        case "input_audio_buffer.speech_stopped":
            setState("Thinking")
        case "conversation.item.input_audio_transcription.completed":
            let text = (ev["transcript"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !text.isEmpty {
                let at = (ev["item_id"] as? String).flatMap { userTurnT[$0] } ?? t
                turns.append(ConverseTurn(role: "user", text: text, tMs: at))
                turns.sort { $0.tMs < $1.tMs }
                out.append(.save)
            }
        case "response.created":
            responseActive = true
        case "response.output_audio.delta":
            if let item = ev["item_id"] as? String, let b64 = ev["delta"] as? String,
               let pcm = Data(base64Encoded: b64), !pcm.isEmpty {
                playingItem = item
                playing = true
                out.append(.play(itemId: item, pcm: pcm))
                setState(muted ? "Muted" : "Speaking")
            }
        case "response.output_audio_transcript.delta":
            let key = (ev["item_id"] as? String) ?? (ev["response_id"] as? String) ?? "r"
            workerTurn(key, at: t).text += ev["delta"] as? String ?? ""
        case "response.output_audio_transcript.done":
            let key = (ev["item_id"] as? String) ?? (ev["response_id"] as? String) ?? "r"
            if let full = ev["transcript"] as? String, !full.isEmpty { workerTurn(key, at: t).text = full }
            out.append(.save)
        case "response.function_call_arguments.done":
            out.append(contentsOf: toolCall(ev["call_id"] as? String, ev["name"] as? String, ev["arguments"] as? String, at: t))
        case "response.done":
            responseActive = false
            responses += 1
            let r = ev["response"] as? [String: Any] ?? [:]
            for o in r["output"] as? [[String: Any]] ?? [] where (o["type"] as? String) == "function_call" {
                out.append(contentsOf: toolCall(o["call_id"] as? String, o["name"] as? String, o["arguments"] as? String, at: t))
            }
            if !playing { setState(muted ? "Muted" : "Listening") }
        case "error":
            let e = ev["error"] as? [String: Any]
            let msg = (e?["message"] as? String) ?? (e?["code"] as? String) ?? "error"
            // Truncating an item the server already dropped is harmless noise.
            if !msg.contains("truncate") { out.append(.error(msg)) }
        default:
            break
        }
        out.append(contentsOf: drain())
        return out
    }

    private func workerTurn(_ key: String, at t: Int) -> ConverseTurnRef {
        if let i = turns.lastIndex(where: { $0.role == "worker" && $0.key == key }) {
            return ConverseTurnRef(core: self, index: i)
        }
        turns.append(ConverseTurn(role: "worker", text: "", tMs: t, key: key))
        return ConverseTurnRef(core: self, index: turns.count - 1)
    }

    fileprivate func setText(_ i: Int, _ s: String) { turns[i].text = s }
    fileprivate func text(_ i: Int) -> String { turns[i].text }

    private func toolCall(_ callId: String?, _ name: String?, _ args: String?, at t: Int) -> [ConverseAction] {
        guard let callId, !callId.isEmpty, let name, !name.isEmpty, !seenCalls.contains(callId) else { return [] }
        seenCalls.insert(callId)
        openCalls.insert(callId)
        toolCalls += 1
        turns.append(ConverseTurn(role: "system", text: "Tool \(name): \(args ?? "{}")", tMs: t))
        setState("Thinking")
        return [.callTool(callId: callId, name: name, arguments: args ?? "{}"), .save]
    }

    /// The tool route answered: give the model its output and let it speak.
    func toolResult(callId: String, name: String, output: String, now tMs: Int? = nil) -> [ConverseAction] {
        let t = tMs ?? elapsedMs
        touch(t)
        turns.append(ConverseTurn(role: "system", text: "\(name) answered: " + String(output.prefix(600)), tMs: t))
        openCalls.remove(callId)
        var out: [ConverseAction] = [
            .send([
                "type": "conversation.item.create",
                "item": [
                    "type": "function_call_output",
                    "call_id": callId,
                    "output": output,
                ] as [String: AnyHashable],
            ]),
        ]
        if openCalls.isEmpty { out.append(.send(["type": "response.create"])) }
        out.append(.save)
        return out
    }

    /// A mic chunk to send, or nothing while muted.
    func audioChunk(_ pcm16: Data) -> [String: AnyHashable]? {
        guard !muted, !pcm16.isEmpty else { return nil }
        return ["type": "input_audio_buffer.append", "audio": pcm16.base64EncodedString()]
    }

    func note(_ text: String) {
        turns.append(ConverseTurn(role: "system", text: text, tMs: elapsedMs))
    }

    /// The transcript so far as resume context for a re-mint: the newest
    /// turns that fit in `maxChars`, oldest first.
    static func resumeText(_ turns: [ConverseTurn], maxChars: Int = resumeMaxChars) -> String {
        var lines: [String] = []
        var used = 0
        for t in turns.reversed() where t.role != "system" {
            let who = t.role == "user" ? "Owner" : "You"
            let line = "\(who): \(t.text)"
            if used + line.count + 1 > maxChars {
                if lines.isEmpty { lines.append(String(line.suffix(maxChars))) }
                break
            }
            lines.append(line)
            used += line.count + 1
        }
        return lines.reversed().joined(separator: "\n")
    }

    /// The conversation record POSTed to /api/converse/{w}/conversations.
    func record(id: String, rev: Int, ended: Date?) -> [String: Any] {
        var r: [String: Any] = [
            "id": id,
            "engine": "openai-native",
            "started_at": Int(startedAt.timeIntervalSince1970 * 1000),
            "turns": turns.map(\.json),
            "usage": ["tool_calls": toolCalls, "responses": responses],
            "rev": rev,
        ]
        if let ended { r["ended_at"] = Int(ended.timeIntervalSince1970 * 1000) }
        return r
    }
}

/// Mutable handle on one turn inside the core (the delta appends).
struct ConverseTurnRef {
    let core: ConverseCore
    let index: Int
    var text: String {
        get { core.text(index) }
        nonmutating set { core.setText(index, newValue) }
    }
}
