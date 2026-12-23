import XCTest

/// The native Converse conversation's event logic (ConverseCore.swift): what
/// the app sends to OpenAI Realtime and to amux for each server event. The
/// socket and the audio engine are not here; this is everything they obey.
final class ConverseCoreTests: XCTestCase {
    private func sends(_ a: [ConverseAction]) -> [[String: AnyHashable]] {
        a.compactMap { if case .send(let e) = $0 { return e } else { return nil } }
    }

    private func pcm(_ frames: Int) -> String { Data(count: frames * 2).base64EncodedString() }

    func testOpenSendsTheAudioFormatOnce() {
        let c = ConverseCore()
        let out = sends(c.opened())
        XCTAssertEqual(out.count, 1)
        XCTAssertEqual(out[0]["type"] as? String, "session.update")
        let session = out[0]["session"] as? [String: AnyHashable]
        let audio = session?["audio"] as? [String: AnyHashable]
        let input = audio?["input"] as? [String: AnyHashable]
        XCTAssertEqual((input?["format"] as? [String: AnyHashable])?["rate"] as? Int, 24000)
    }

    /// The event OpenAI sends right after the socket opens when the account has
    /// no credits (captured 2026-12-22). It must end the call with a reason the
    /// owner can act on; before, the app reconnected forever and showed nothing.
    func testNoCreditsEndsTheCallWithAReason() {
        let c = ConverseCore()
        _ = c.opened()
        let out = c.handle(["type": "error", "error": ["type": "insufficient_quota", "code": "credit_balance_exhausted",
            "message": "You have no credits remaining."] as [String: Any]])
        let fatal = out.compactMap { if case .fatal(let m) = $0 { return m } else { return nil } }
        XCTAssertEqual(fatal.count, 1)
        XCTAssertTrue(fatal.first?.contains("no credits left") ?? false)
        XCTAssertTrue(c.turns.contains { $0.role == "system" && $0.text.contains("no credits left") })
    }

    /// A passing error (a truncate race, a rate limit) stays a shown error and
    /// does not end the call.
    func testOrdinaryErrorDoesNotEndTheCall() {
        let c = ConverseCore()
        _ = c.opened()
        let out = c.handle(["type": "error", "error": ["type": "invalid_request_error", "code": "rate_limit_exceeded",
            "message": "slow down"] as [String: Any]])
        XCTAssertTrue(out.contains(.error("slow down")))
        XCTAssertFalse(out.contains { if case .fatal = $0 { return true } else { return false } })
    }

    func testBargeInStopsPlaybackAndTruncatesToWhatWasHeard() {
        let c = ConverseCore()
        _ = c.opened()
        let played = c.handle(["type": "response.output_audio.delta", "item_id": "item_A", "delta": pcm(2400)])
        XCTAssertTrue(played.contains(.play(itemId: "item_A", pcm: Data(count: 4800))))
        XCTAssertEqual(c.state, "Speaking")

        let out = c.handle(["type": "input_audio_buffer.speech_started", "item_id": "u1"], playedMs: 1234)
        XCTAssertEqual(out.first, .stopPlayback, "silence comes first")
        let tr = sends(out)
        XCTAssertEqual(tr.count, 1)
        XCTAssertEqual(tr[0]["type"] as? String, "conversation.item.truncate")
        XCTAssertEqual(tr[0]["item_id"] as? String, "item_A")
        XCTAssertEqual(tr[0]["content_index"] as? Int, 0)
        XCTAssertEqual(tr[0]["audio_end_ms"] as? Int, 1234)
        XCTAssertFalse(out.contains { if case .send(let e) = $0 { return (e["type"] as? String) == "response.cancel" } else { return false } },
                       "the server cancels the response itself (interrupt_response)")
        XCTAssertEqual(c.state, "Listening")
    }

    func testSpeechWithNothingPlayingDoesNotTruncate() {
        let c = ConverseCore()
        let out = c.handle(["type": "input_audio_buffer.speech_started", "item_id": "u1"], playedMs: 500)
        XCTAssertFalse(out.contains(.stopPlayback))
        XCTAssertTrue(sends(out).isEmpty)
    }

    func testAFunctionCallIsRequestedOncePerCallId() {
        let c = ConverseCore()
        let a = c.handle(["type": "response.function_call_arguments.done", "call_id": "call_1",
                          "name": "amux_call", "arguments": "{\"method\":\"GET\",\"path\":\"/api/board\"}"])
        let b = c.handle(["type": "response.done", "response": ["output": [
            ["type": "function_call", "call_id": "call_1", "name": "amux_call", "arguments": "{}"],
            ["type": "function_call", "call_id": "call_2", "name": "ask_worker", "arguments": "{\"request\":\"status\"}"],
        ]]])
        let calls = (a + b).compactMap { act -> String? in
            if case .callTool(let id, _, _) = act { return id } else { return nil }
        }
        XCTAssertEqual(calls, ["call_1", "call_2"])
        XCTAssertEqual(c.toolCalls, 2)
        XCTAssertTrue(a.contains(.callTool(callId: "call_1", name: "amux_call",
                                           arguments: "{\"method\":\"GET\",\"path\":\"/api/board\"}")),
                      "the raw arguments string goes to the tool route untouched")
    }

    func testAToolResultGoesBackAndTheModelIsAskedToSpeak() {
        let c = ConverseCore()
        let out = c.toolResult(callId: "call_9", name: "ask_worker", output: "{\"reply\":\"green\"}")
        let s = sends(out)
        XCTAssertEqual(s.count, 2)
        XCTAssertEqual(s[0]["type"] as? String, "conversation.item.create")
        let item = s[0]["item"] as? [String: AnyHashable]
        XCTAssertEqual(item?["type"] as? String, "function_call_output")
        XCTAssertEqual(item?["call_id"] as? String, "call_9")
        XCTAssertEqual(item?["output"] as? String, "{\"reply\":\"green\"}")
        XCTAssertEqual(s[1]["type"] as? String, "response.create")
        XCTAssertTrue(out.contains(.save))
    }

    /// Owner, 12-11: several channels at once. Two calls in one reply hand
    /// back two outputs, and the model is asked to go on only after the last.
    func testParallelCallsAskForOneReplyAfterTheLastResult() {
        let c = ConverseCore()
        _ = c.handle(["type": "response.done", "response": ["output": [
            ["type": "function_call", "call_id": "p1", "name": "ask_worker", "arguments": "{}"],
            ["type": "function_call", "call_id": "p2", "name": "worker_board", "arguments": "{\"action\":\"list\"}"],
        ]]])
        XCTAssertEqual(c.openCalls, ["p1", "p2"])
        let first = sends(c.toolResult(callId: "p2", name: "worker_board", output: "{}"))
        XCTAssertEqual(first.map { $0["type"] as? String }, ["conversation.item.create"], "one call still open: no reply yet")
        let last = sends(c.toolResult(callId: "p1", name: "ask_worker", output: "{}"))
        XCTAssertEqual(last.map { $0["type"] as? String }, ["conversation.item.create", "response.create"])
        XCTAssertTrue(c.openCalls.isEmpty)
    }

    /// A fast tool answers while the reply that called it is still streaming.
    /// OpenAI refuses response.create while a response is active, so the app
    /// holds it until that response.done (the browser already did, review 12-22).
    func testAResultDuringAnActiveReplyWaitsForItsDone() {
        let c = ConverseCore()
        _ = c.handle(["type": "response.created"])
        _ = c.handle(["type": "response.function_call_arguments.done", "call_id": "f1", "name": "worker_status", "arguments": "{}"])
        let early = sends(c.toolResult(callId: "f1", name: "worker_status", output: "{}"))
        XCTAssertEqual(early.map { $0["type"] as? String }, ["conversation.item.create"], "the reply is still running")
        let done = sends(c.handle(["type": "response.done", "response": ["output": [
            ["type": "function_call", "call_id": "f1", "name": "worker_status", "arguments": "{}"],
        ]]]))
        XCTAssertEqual(done.map { $0["type"] as? String }, ["response.create"], "asked once, after the reply ended")
    }

    /// A deferred reply that is later asked for directly is asked for once
    /// (land review F1): the next reply's end must not ask again.
    func testADeferredReplySentDirectlyIsNotAskedAgain() {
        let c = ConverseCore()
        _ = c.handle(["type": "response.created"])
        _ = c.handle(["type": "response.function_call_arguments.done", "call_id": "f1", "name": "worker_status", "arguments": "{}"])
        _ = c.toolResult(callId: "f1", name: "worker_status", output: "{}")          // deferred: the reply runs
        _ = c.handle(["type": "response.function_call_arguments.done", "call_id": "f2", "name": "worker_status", "arguments": "{}"])
        _ = c.handle(["type": "response.done", "response": ["output": []]])            // f2 still open: nothing asked
        let direct = sends(c.toolResult(callId: "f2", name: "worker_status", output: "{}"))
        XCTAssertEqual(direct.compactMap { $0["type"] as? String }.filter { $0 == "response.create" }.count, 1, "asked once, now")
        _ = c.handle(["type": "response.created"])
        let next = sends(c.handle(["type": "response.done", "response": ["output": []]]))
        XCTAssertEqual(next.compactMap { $0["type"] as? String }.filter { $0 == "response.create" }.count, 0, "and not again when that reply ends")
    }

    /// The saved record carries the audio that actually flowed, so the server's
    /// per-call log can tell a silent call from a working one.
    func testTheRecordCountsAudioBothWays() {
        let c = ConverseCore()
        _ = c.opened()
        _ = c.audioChunk(Data(count: 4800))   // 100 ms of mic
        _ = c.handle(["type": "response.output_audio.delta", "item_id": "a", "delta": pcm(4800)])   // 200 ms of reply
        _ = c.handle(["type": "response.done", "response": ["usage": [
            "input_token_details": ["audio_tokens": 7], "output_token_details": ["audio_tokens": 11]]]])
        let u = c.record(id: "vx-1", rev: 1, ended: nil)["usage"] as? [String: Any]
        XCTAssertEqual(u?["audio_in_ms"] as? Int, 100)
        XCTAssertEqual(u?["audio_out_ms"] as? Int, 200)
        XCTAssertEqual(u?["input_audio_tokens"] as? Int, 7)
        XCTAssertEqual(u?["output_audio_tokens"] as? Int, 11)
    }

    func testTranscriptsBecomeOrderedTurns() {
        let c = ConverseCore()
        _ = c.handle(["type": "input_audio_buffer.speech_started", "item_id": "u1"], now: 100)
        _ = c.handle(["type": "response.output_audio_transcript.delta", "item_id": "o1", "delta": "All "], now: 900)
        _ = c.handle(["type": "response.output_audio_transcript.delta", "item_id": "o1", "delta": "green"], now: 950)
        // The user's transcript lands after the reply started; it is placed by when they spoke.
        let saved = c.handle(["type": "conversation.item.input_audio_transcription.completed", "item_id": "u1", "transcript": " How is CI? "], now: 1000)
        XCTAssertTrue(saved.contains(.save))
        let done = c.handle(["type": "response.output_audio_transcript.done", "item_id": "o1", "transcript": "All green."], now: 1100)
        XCTAssertTrue(done.contains(.save))
        XCTAssertEqual(c.turns.map(\.role), ["user", "worker"])
        XCTAssertEqual(c.turns.map(\.text), ["How is CI?", "All green."])
        XCTAssertEqual(c.turns[0].tMs, 100)
    }

    func testMuteStopsMicAudio() {
        let c = ConverseCore()
        XCTAssertNotNil(c.audioChunk(Data(count: 4800)))
        c.muted = true
        XCTAssertNil(c.audioChunk(Data(count: 4800)))
        XCTAssertEqual(c.state, "Muted")
    }

    func testResumeTextIsBoundedAndKeepsTheNewestTurns() {
        var turns: [ConverseTurn] = []
        for i in 0..<500 { turns.append(ConverseTurn(role: i % 2 == 0 ? "user" : "worker", text: "turn number \(i)", tMs: i)) }
        turns.append(ConverseTurn(role: "system", text: "Tool amux_call: {}", tMs: 999))
        let r = ConverseCore.resumeText(turns, maxChars: 400)
        XCTAssertLessThanOrEqual(r.count, 400)
        XCTAssertTrue(r.hasSuffix("You: turn number 499"))
        XCTAssertFalse(r.contains("Tool amux_call"), "tool notes are not conversation")
        XCTAssertTrue(ConverseCore.resumeText([]).isEmpty)
    }

    func testTheRecordMatchesTheLogContract() {
        let c = ConverseCore(startedAt: Date(timeIntervalSince1970: 1000))
        _ = c.handle(["type": "conversation.item.input_audio_transcription.completed", "item_id": "u1", "transcript": "hi"], now: 5)
        let live = c.record(id: "cvn-abcdef", rev: 3, ended: nil)
        XCTAssertEqual(live["engine"] as? String, "openai-native")
        XCTAssertEqual(live["started_at"] as? Int, 1_000_000)
        XCTAssertNil(live["ended_at"])
        XCTAssertEqual(live["rev"] as? Int, 3)
        XCTAssertEqual((live["turns"] as? [[String: Any]])?.first?["role"] as? String, "user")
        XCTAssertNotNil(c.record(id: "cvn-abcdef", rev: 4, ended: Date())["ended_at"])
    }

    func testAnIdleCallEndsAfterItsLimitAndActivityResetsIt() {
        let c = ConverseCore()
        XCTAssertFalse(c.idleExpired(now: 10_000_000), "0 means never")
        c.idleLimitMs = 60_000
        XCTAssertFalse(c.idleExpired(now: 59_000))
        XCTAssertTrue(c.idleExpired(now: 60_000))
        _ = c.handle(["type": "input_audio_buffer.speech_started", "item_id": "u1"], now: 70_000)
        XCTAssertFalse(c.idleExpired(now: 100_000), "speech resets the clock")
        XCTAssertTrue(c.idleExpired(now: 130_000))
        _ = c.handle(["type": "response.function_call_arguments.done", "call_id": "c1", "name": "worker_status", "arguments": "{}"], now: 131_000)
        XCTAssertFalse(c.idleExpired(now: 900_000), "a running tool is not idle")
        _ = c.toolResult(callId: "c1", name: "worker_status", output: "{}", now: 900_000)
        _ = c.handle(["type": "response.done", "response": [:] as [String: Any]], now: 900_000)
        XCTAssertFalse(c.idleExpired(now: 959_000))
        XCTAssertTrue(c.idleExpired(now: 960_000))
    }

    func testTypedTextIsAUserTurnAndAReply() {
        let c = ConverseCore()
        let a = c.typed("  list my schedules ", now: 5)
        XCTAssertEqual(c.turns.last?.text, "list my schedules")
        XCTAssertEqual(c.turns.last?.role, "user")
        guard case .send(let item) = a[0], case .send(let reply) = a[1] else { return XCTFail("\(a)") }
        XCTAssertEqual(item["type"] as? String, "conversation.item.create")
        XCTAssertEqual(reply["type"] as? String, "response.create")
        XCTAssertTrue(c.typed("   ").isEmpty)
    }

    func testOnlyChangedFactsAreSent() {
        XCTAssertEqual(ConverseCore.changedFacts(old: nil, new: ["status": "a"]), [], "the first read is the baseline")
        XCTAssertEqual(ConverseCore.changedFacts(old: ["status": "a", "card": "x", "worker": "w"], new: ["status": "b", "card": "x", "worker": "v"]), ["status"])
        let item = ConverseCore.contextItem("[live update] Status: idle")
        XCTAssertEqual((item["item"] as? [String: AnyHashable])?["role"] as? String, "system")
    }
}
