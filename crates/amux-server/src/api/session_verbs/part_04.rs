use super::*;

/// Policy knob for the background-manager guard, owned by the human exactly
/// like D2's `rate_limit_action`: `collapse` (default — press esc, verify,
/// deliver) or `refuse` (detect and leave the view for a person). Default is
/// opt-OUT because a fleet whose lanes go unreachable is the failure ethos
/// rule 1 is about; anything unrecognised means the default.
pub(super) fn bg_view_collapse_enabled() -> bool {
    !matches!(
        crate::environment::process("AMUX_BG_VIEW_ACTION")
            .unwrap_or_default()
            .trim(),
        "refuse" | "off" | "0"
    )
}

/// The refusal text, naming WHICH of the three honest states we are in — the
/// caller cannot act on "it is in the background view" alone, because the next
/// step differs: wait (mid-turn), look at the pane (esc did not work), or
/// change the pref. Every variant keeps [`BG_VIEW_REFUSAL_PREFIX`].
pub(super) fn bg_view_refusal(generating: bool) -> String {
    let tail = if !bg_view_collapse_enabled() {
        " — press esc or enter in the pane to collapse it \
         (auto-collapse is off: AMUX_BG_VIEW_ACTION=refuse)"
    } else if generating {
        " — the lane is mid-turn, so amux did not press esc (it would interrupt the run); \
         retry at the next turn boundary or press esc in the pane"
    } else {
        " — amux pressed esc and the view did not collapse; press esc or enter in the pane"
    };
    format!(
        "{BG_VIEW_REFUSAL_PREFIX} (its composer starts a new task, not a message to this \
         session){tail}"
    )
}

/// The HTTP status a `(false, msg)` outcome from the session-verb path
/// deserves, plus a static next step for the SPA to render.
///
/// **A 500 must mean "amux broke".** Everything below is amux working
/// correctly and DECLINING, and shipping a refusal as 500 is not cosmetic:
/// 15 of the 19 errors in the 6h window before this was written were one
/// refusal (the background-conversation guard) wearing a 500, and
/// `runtime_jobs::autofix` files a board card for every distinct 5xx
/// signature — so a miscoded refusal spends a lane's whole turn on a non-bug.
/// 409 is this repo's idiom for "declined, and here is the way out" (the board
/// gates answer 409 with a `cli:` hint); the hint here is that field.
///
/// Derived from the outcome string for the same reason [`submit_verdict_of`]
/// is — `send_text` hands `(bool, String)` to a long list of callers and
/// widening that signature would touch every one of them — and it pays the
/// same price for drift. That price is covered by
/// `every_send_failure_literal_is_classified`, which extracts every
/// `(false, "…")` literal in THIS FILE at compile time and fails if one of
/// them is neither a known refusal nor a known hard failure. A new refusal
/// added later cannot silently land in the 500 bucket.
pub(crate) fn send_failure_status(msg: &str) -> (StatusCode, Option<&'static str>) {
    let m = msg.trim();
    // THE WRAPPER CARRIES THE REAL OUTCOME. A send to a stopped lane auto-wakes
    // it, and a wake that legitimately declines comes back as
    // "auto-wake failed: session is archived; wake it first" — a refusal with an
    // obvious next step, wearing a prefix that reads like a crash. Classifying
    // the wrapper buried every one of them at 500. Recurse on the inner message
    // instead; a genuinely broken wake ("auto-wake failed: tmux refused") still
    // falls through to 500 because the inner text is unclassified.
    if let Some(inner) = m.strip_prefix("auto-wake failed: ") {
        return send_failure_status(inner);
    }
    // --- 403: the target exists and is deliberately closed to this caller.
    //     An isolated lane refuses amux automation and takes the owner's send
    //     (AMUX-3764), so this is a policy refusal with an obvious next step,
    //     not a fault. 500 would file it as a bug and send someone debugging.
    //
    //     403, NOT 409 (AMUX-5241). The peer-send gate (`isolated_peer_refusal`)
    //     already answered 403 with `code: isolated_target`, while this arm,
    //     reached by every automated producer that goes through the send path,
    //     answered 409 like a transient state. desktop's scheduled escalation
    //     into an isolated lane read as "retry later" and the first scoring
    //     round was lost. One refusal, one status, one code: see
    //     `send_failure_code`.
    if m.starts_with(ISOLATED_REFUSAL_PREFIX) {
        return (
            StatusCode::FORBIDDEN,
            Some(
                "this lane is isolated: amux automation is not delivered into it. Send as the \
                 owner, or clear CC_ISOLATED on the lane if it should take automation.",
            ),
        );
    }
    // --- 409: an empty send found a message the lane already received still
    //     in its input box, and pressing Enter would deliver it twice. Nothing
    //     was sent; the lane needs its composer cleared, not a retry.
    if m.starts_with("the input box shows a message this worker already received") {
        return (
            StatusCode::CONFLICT,
            Some("the lane's input box still holds a message it already received; clear it in the terminal instead of sending again"),
        );
    }
    // --- 409: amux's own paste of this exact message is already in the
    //     composer and will be submitted at the next idle boundary. Nothing is
    //     lost and nothing needs retrying; 500 would send someone debugging.
    if m.starts_with("this message is already pasted in the composer") {
        return (
            StatusCode::CONFLICT,
            Some("the message is in the lane's composer and submits at its next idle boundary; do not resend it"),
        );
    }
    // --- 409: the composer still holds text after two C-u clears, usually
    //     because a picker or dialog is covering it (9397589f). The send was
    //     ABORTED before pasting so nothing got concatenated; nothing was
    //     delivered and the lane's own state has to change first.
    if m.starts_with("composer could not be cleared before pasting") {
        return (
            StatusCode::CONFLICT,
            Some("nothing was pasted: the lane's composer holds text or a dialog is open. Open the worker, submit or clear what is there, then resend"),
        );
    }
    // --- 404: the target does not exist.
    if m.starts_with("session '") && m.ends_with("not found") {
        return (
            StatusCode::NOT_FOUND,
            Some("GET /api/sessions lists the live lanes"),
        );
    }
    // --- 400: the request itself is malformed. Retrying verbatim cannot work.
    if m == "invalid session name" {
        return (
            StatusCode::BAD_REQUEST,
            Some("session names are letters, digits, '.', '_' and '-'"),
        );
    }
    if m.starts_with("key '") && m.ends_with("not in allowed set") {
        return (
            StatusCode::BAD_REQUEST,
            Some("the allowed keys are named in the message"),
        );
    }
    // --- 501: honest degradation. The capability is ABSENT, not broken — the
    //     same shape as /api/email/search on an unconnected account, which is
    //     deliberately not a bug and deliberately not filed by the autofix.
    if m.starts_with("herdr-backed session start is not ported") {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Some("herdr session start is not ported to this origin — start the lane from herdr"),
        );
    }
    if m.starts_with(HERDR_NOT_ADDRESSABLE) {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Some("this lane is herdr-backed but has no addressable workspace — check AMUX_HERDR_SESSION and that the worker exists"),
        );
    }
    if m == super::super::iterm2::PANE_GONE || m == super::super::iterm2::NOT_OURS_TO_STOP {
        return (StatusCode::CONFLICT, Some("the worker is attached to a pane in iTerm2, which only you open and close"));
    }
    if m == super::super::iterm2::UNANSWERED {
        return (StatusCode::SERVICE_UNAVAILABLE, Some("check that iTerm2 is running and amux has Automation access to it"));
    }
    // --- 409: amux declined because of the lane's CURRENT state. Every one of
    //     these names the state and a way out, and every one becomes deliverable
    //     on its own without anybody fixing amux.
    let conflict: &[(&str, &str)] = &[
        ("boot readiness not freshly observed", "message remains queued; wait for the new provider's idle empty composer, inspect startup if it does not become ready; do not send a duplicate"),
        ("worker is not ready; durable message remains queued", "message remains queued; start or recover the worker and wait for its idle empty composer; do not send a duplicate"),
        ("composer contains a draft", "message remains queued; inspect and submit or deliberately discard the existing draft in the pane before delivery can resume"),
        ("composer draft appeared before paste", "existing draft was preserved; inspect and submit or deliberately discard it in the pane before the queued delivery resumes"),
        ("not running", "POST /api/sessions/<name>/start, or send again to auto-wake it"),
        ("worker is still starting", "wait for the provider terminal to be ready, then retry the retained message"),
        // The keys landed and Claude Code did not take them. amux did its job
        // and the composer declined, so the text is still in the input box —
        // recoverable, and the caller needs to know it is NOT delivered.
        // `submit_verdict_of` already calls this "stuck"; the status code was
        // the only place still calling it a crash.
        (
            "not submitted",
            "the text is sitting in the lane's composer, NOT delivered — retry at the next              turn boundary",
        ),
        (
            "session is open in another app",
            "Codex is showing its retry screen; close the other owner or press retry in the pane, and the durable message remains queued",
        ),
        ("session is in resume picker", "choose a conversation in the pane, or send the Escape key"),
        (
            BG_VIEW_REFUSAL_PREFIX,
            "the text was NOT delivered; retry once the pane leaves the background-conversation view",
        ),
        ("session at a selector", "a prompt is open in the pane — answer it, then retry"),
        ("session started generating", "retry at the next turn boundary, or POST with deliver_now"),
        // DEFERRED, NOT FAILED, AND MUST NOT BE RESENT (5d8edd55 added the
        // outcome; this arm classifies it). The text is already in the lane's
        // composer and amux submits it itself at the next idle boundary. As an
        // unclassified literal it answered 500, so a client read a message that
        // was in flight as a failed send, which is the "these messages are just
        // not appearing to have been sent" report. The hint says "do not
        // resend" because a resend would paste the same text a second time.
        // Safe as a 409: the client auto-retries only rows flagged `retryable`,
        // which `transient_send_refusal` sets for three other prefixes, not this.
        (
            "this message is already pasted in the composer",
            "nothing to do: the text is already pasted and amux submits it at the next idle boundary; do not resend, or it will be pasted twice",
        ),
        ("structured worker state", "retry when the worker's structured state confirms an idle boundary"),
        ("started, but durable resume context", "repair the worker's durable task/directory context before resuming"),
        ("saved resume context", "reconcile the worker identity and active card before restarting"),
        ("active task directory", "restore the recorded task directory or explicitly change the worker directory"),
        ("durable worker directory", "record an absolute directory for this worker before restarting"),
        ("session is blocked", "remove the lane from ~/.amux/blocked-sessions.txt"),
        ("session is archived", "POST /api/sessions/<name>/wake first"),
        // A paused worker refuses amux automation and a start until it is
        // resumed (9af1c88b, AMUX-4574). A policy refusal with an obvious next
        // step: before these arms it answered 500, so every sweep counted
        // "auto-wake failed: worker is paused" as a server fault.
        ("target is paused", "resume the worker first (amux resume); the owner's own send still works"),
        ("worker is paused", "resume the worker first (amux resume)"),
        ("session is paused", "resume the worker first (amux resume)"),
        // The owner stopped this worker; automated starters hold until an
        // explicit start (9370acf06, owner_stop_held).
        ("stopped by its owner", "start it explicitly (amux start); automation will not restart a worker its owner stopped"),
        (
            "worker is held for human artifact review",
            "inspect the retained terminal and artifacts in Projects, then approve or reject the current review",
        ),
        ("terminal client attached", "a terminal client owns the size — detach it, or resize there"),
        ("no agents panel on screen", "open the agents panel in the pane (left arrow) first"),
        ("could not enter agent select mode", "the pane did not enter select mode — retry"),
        ("agent panel closed mid-navigation", "the panel closed under the navigation — retry"),
    ];
    for (needle, hint) in conflict {
        if m.starts_with(needle) {
            return (StatusCode::CONFLICT, Some(hint));
        }
    }
    // --- 500: unhandled. tmux/keys/fs actually failed. THIS is what the
    //     autofix watcher should be spending lanes on.
    (StatusCode::INTERNAL_SERVER_ERROR, None)
}

/// The literal every isolation refusal starts with. Shared by the classifier
/// and `send_failure_code` so the status and the code cannot drift apart.
pub(crate) const ISOLATED_REFUSAL_PREFIX: &str = "target is an isolated (raw-agent) worker";

/// A machine-readable code for a send refusal, beside the HTTP status.
///
/// Only isolation has one today, and it is the SAME `isolated_target` code the
/// peer gate (`isolated_peer_refusal`) has always returned, so a caller can
/// branch on one field no matter which layer refused (AMUX-5241). The
/// "auto-wake failed: " wrapper is unwrapped the same way
/// `send_failure_status` unwraps it.
pub(crate) fn send_failure_code(msg: &str) -> Option<&'static str> {
    let m = msg.trim();
    let m = m.strip_prefix("auto-wake failed: ").unwrap_or(m);
    if m == "worker_group_boundary" || m == "peer_receive_denied" { return Some(if m == "worker_group_boundary" { "worker_group_boundary" } else { "peer_receive_denied" }); }
    m.starts_with(ISOLATED_REFUSAL_PREFIX).then_some("isolated_target")
}

/// A verb's `(ok, msg)` rendered as its HTTP answer, classified by
/// [`send_failure_status`]. Shared by `archive`/`wake`/`reset` so they cannot
/// disagree with `send` about what "session is blocked" costs — all three used
/// to answer a flat 500 for every failure, refusals included.
pub(super) fn verb_resp(ok: bool, msg: String) -> Response {
    let (code, fix) = if ok {
        (StatusCode::OK, None)
    } else {
        send_failure_status(&msg)
    };
    let mut body = json!({"ok": ok, "message": msg});
    if let Some(fix) = fix {
        body["fix"] = json!(fix);
    }
    if let Some(c) = (!ok).then(|| send_failure_code(&msg)).flatten() {
        body["code"] = json!(c);
    }
    jresp(code, body)
}

/// Submission may be accepted into Claude's native queue before a user turn
/// exists. Require the provider's exact enqueue content and timestamp, never
/// infer acceptance from a busy badge or from old identical text.
/// How much of a transcript's tail can prove a send landed. 256 KB was too
/// little: Claude Code now writes attachment records of 90-130 KB beside the
/// prompt, so seconds into a turn the prompt was out of the window, the check
/// read "never got the message" and sent it again (long-form-videos, 2026-11-01:
/// prompt at byte 703 of a 542,708-byte transcript, same_text=0).
pub(super) const SUBMISSION_TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// The last look before a second copy, which costs a turn: run once, so it can read more.
pub(super) const RESEND_TAIL_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn jsonl_submission_since(name: &str, text: &str, since: f64) -> bool {
    jsonl_submission_in_tail(name, text, since, SUBMISSION_TAIL_BYTES)
}

pub(super) fn jsonl_submission_in_tail(name: &str, text: &str, since: f64, tail_bytes: u64) -> bool {
    let Some(path) = session_jsonl_path(name) else {
        return false;
    };
    let records = iter_jsonl_tail(&path, tail_bytes);
    // AMUX-5018's regression check. One send that lands TWICE is invisible to
    // every existing signal: `submission_records_have` answers "did it land",
    // which is `true` for one copy and `true` for three, and the sender's
    // receipt says "sent" either way.
    //
    // The 2026-09-23 specimen was one stored row and three arrivals, spliced
    // identically each time. It no longer reproduces on three probes across
    // both the direct and queued paths, and "no longer reproduces" is not a
    // check. This is.
    let landed = submission_delivery_count(&records, text, since);
    if landed > 1 {
        tracing::warn!(
            session = name,
            landed,
            measured = true,
            n_considered = records.len(),
            verdict = "message_redelivered",
            "one stored message reached the transcript more than once — the \
             sender was told 'sent' once (AMUX-5018)"
        );
    }
    landed > 0 || submission_records_have(&records, text, since)
}

/// How MANY times one submitted text appears among the records since the send.
///
/// Split from `submission_records_have` rather than folded into it, because the
/// two questions have different right answers: acceptance wants "at least one"
/// and must stay cheap and early-returning, while re-delivery only exists as a
/// COUNT. A bool cannot express it, which is why three arrivals were reported
/// as one delivery for as long as they were.
pub(super) fn submission_delivery_count(records: &[Value], text: &str, since: f64) -> usize {
    let needle = text.trim();
    if needle.is_empty() {
        return 0;
    }
    records
        .iter()
        .filter(|rec| {
            let msg = &rec["message"];
            let role = msg["role"]
                .as_str()
                .or_else(|| rec["type"].as_str())
                .unwrap_or("");
            if role != "user" {
                return false;
            }
            let hit = match &msg["content"] {
                Value::String(s) => jsonl_content_matches(s, needle),
                Value::Array(items) => items
                    .iter()
                    .any(|c| c["text"].as_str().is_some_and(|t| jsonl_content_matches(t, needle))),
                _ => false,
            };
            hit && rec["timestamp"]
                .as_str()
                .and_then(parse_iso8601)
                .is_some_and(|ts| ts >= since - 2.0)
        })
        .count()
}

pub(super) fn submission_records_have(records: &[Value], text: &str, since: f64) -> bool {
    jsonl_records_have(records, text, since)
        || (!text.trim().is_empty()
            && records.iter().any(|record| {
                // A message sent to a busy worker has no `user` record yet: it
                // sits as an enqueue and a queued_command attachment, wrapped
                // (<pasted_content ...>). Reading
                // only an exact enqueue called it lost and sent it again 90 s
                // later, to a card already closed (AF, 2026-11-01: shipit
                // MSG-1; this lane's own 15:49 message, twice).
                let queued = match record["type"].as_str() {
                    Some("queue-operation") if record["operation"].as_str() == Some("enqueue") => record["content"].as_str(),
                    Some("attachment") if record["attachment"]["type"].as_str() == Some("queued_command") => {
                        record["attachment"]["prompt"].as_str()
                    }
                    _ => None,
                };
                queued.is_some_and(|content| unwrapped_prompt(content) == text.trim())
                    && record["timestamp"]
                        .as_str()
                        .and_then(parse_iso8601)
                        .is_some_and(|ts| ts >= since)
            }))
}

/// A queued prompt without the `<pasted_content ...>` wrapper Claude Code puts
/// around a paste. The receipt stays an exact match: a substring, or an earlier
/// identical send, is not this delivery.
pub(super) fn unwrapped_prompt(content: &str) -> &str {
    let t = content.trim();
    t.strip_prefix("<pasted_content")
        .and_then(|r| r.split_once('>'))
        .and_then(|(_, r)| r.rsplit_once("</pasted_content"))
        .map_or(t, |(body, _)| body.trim())
}

/// Muse's durable proof that a message was submitted — the analogue of
/// `jsonl_submission_since` for Claude.
///
/// Muse writes `runtime.session.user_intent.accepted` into its session transcript at the
/// moment it accepts a prompt, with the text in `refill_blocks`. That record is the same
/// class of evidence as Claude's JSONL user message: written by the AGENT on acceptance,
/// not inferred from the pane.
///
/// Without it a muse send that worked was reported "not submitted — text is sitting in the
/// input box", because every read `verify_submitted` had was Claude-shaped. Measured live:
/// the pane showed the prompt answered while the API returned ok:false, which makes callers
/// re-send a message the agent is already working on.
pub(crate) fn muse_user_intent_since(name: &str, text: &str, since: f64) -> bool {
    let needle = text.trim();
    if needle.is_empty() {
        return false;
    }
    let id = meta_str(&load_meta(name), "muse_session_id");
    if id.is_empty() {
        return false;
    }
    let Some(dir) = muse_scan_sessions(&muse_sessions_root()).get(&id).cloned() else {
        return false;
    };
    let path = dir.join("session.jsonl");
    let Ok(meta) = std::fs::metadata(&path) else {
        return false;
    };
    // The transcript must have been written since the send. Muse nests records as escaped
    // JSON strings, so the timestamp beside a given intent is awkward to attribute; the file
    // mtime is a coarser but honest bound, and the needle is text we sent seconds ago.
    let fresh = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() >= since - 1.0)
        .unwrap_or(false);
    if !fresh {
        return false;
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return false;
    };
    let start = bytes.len().saturating_sub(262_144);
    let tail = String::from_utf8_lossy(&bytes[start..]);
    muse_intent_in_tail(&tail, needle)
}

/// Pure scan, so it is testable against a planted transcript rather than a file mock.
pub(crate) fn muse_intent_in_tail(tail: &str, needle: &str) -> bool {
    tail.match_indices("user_intent.accepted").any(|(i, _)| {
        let end = tail.len().min(i + 8192);
        tail[i..end].contains(needle)
    })
}

/// Whether a JSONL content string matches the sent needle.
///
/// The dashboard stamps non-slash messages as `[HH:MM author] original_text`,
/// so the JSONL content is the needle plus a prefix of ~20-60 chars. Plain
/// `contains` would false-positive if message A is a substring of a completely
/// different, much longer message B sent within the same 2-second window.
/// Guarding with a length bound prevents that: 200 chars of overhead covers
/// any plausible timestamp/author prefix while rejecting unrelated messages.
pub(crate) fn jsonl_content_matches(content: &str, needle: &str) -> bool {
    content.contains(needle) && content.len() <= needle.len() + 200
}

/// The evidence scan itself, over already-parsed records — pure so it can be
/// tested against a planted transcript rather than a mock of the file reader.
pub(crate) fn jsonl_records_have(recs: &[Value], needle: &str, since: f64) -> bool {
    if needle.trim().is_empty() {
        return false;
    }
    let needle = needle.trim();
    for rec in recs.iter().rev() {
        let msg = &rec["message"];
        let role = msg["role"]
            .as_str()
            .or_else(|| rec["type"].as_str())
            .unwrap_or("");
        if role != "user" {
            continue;
        }
        let hit = match &msg["content"] {
            Value::String(s) => jsonl_content_matches(s, needle),
            Value::Array(items) => items.iter().any(|c| {
                c["text"]
                    .as_str()
                    .map(|t| jsonl_content_matches(t, needle))
                    .unwrap_or(false)
            }),
            _ => false,
        };
        if !hit {
            continue;
        }
        let Some(ts) = rec["timestamp"].as_str().and_then(parse_iso8601) else {
            continue;
        };
        if ts >= since - 2.0 {
            // small slack for clock/rounding, as python
            return true;
        }
    }
    false
}

/// What ONE pane frame says about our message. Pure: everything the verifier
/// decides from a frame is decided here, so the decision can be tested against
/// the real incident's frames instead of against a paraphrase of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameRead {
    /// Claude Code has not drawn its composer at all. NOT "submitted" (AC-271).
    NoUi,
    /// The composer is drawn and does not hold our text.
    Cleared,
    /// Our text is still sitting in the composer while the lane is generating.
    /// Generation does not prove that Enter accepted it into the native queue.
    StillThereGenerating,
    /// Our text is still sitting in the composer with the lane idle. Nothing is
    /// going to submit it.
    StillThereIdle,
    /// The composer holds a COLLAPSED PASTE (`[Pasted text #12 +4 lines]`), so
    /// the text itself is not in the frame and cannot be compared to ours.
    ///
    /// Its own variant rather than folded into `NoUi` (AMUX-3880), because the
    /// two want opposite handling and folding them cost a real delivery.
    /// `NoUi` means "Claude Code has not painted yet", and the right response is
    /// to WAIT. This means "the composer is painted and holding something
    /// unsubmitted", and waiting is exactly wrong — the Enter needs pressing
    /// again.
    ///
    /// AMUX-3876 mapped this to `NoUi` to stop it reading as `Cleared`, which
    /// fixed the false CONFIRMED and left the message stranded: the retry lives
    /// past the `StillThereIdle` arm, and a waiting arm never reaches it.
    ///
    /// WHY THE SEND MAY ACT ON THIS WHERE `ghost_rescue` MAY NOT. That sweep
    /// refuses to submit a collapsed paste because it cannot prove the content
    /// is the message it means, and it is right: it runs minutes later, holding
    /// no lock. Inside `send_text` the claim is provable — `session_send_lock`
    /// is held across paste, Enter and verify precisely so nothing else can type
    /// into the pane (its own doc says the sweep must never fire an Enter into a
    /// pane a send is mid-way through), and we pasted seconds ago. Same evidence
    /// standard, different evidence available.
    CollapsedPaste,
}

/// Does the FINAL frame — the one read after the retry loop gives up — PROVE
/// the message was submitted?
///
/// `false` does not mean "not submitted". It means this frame did not prove it,
/// and the durable JSONL record is the arbiter instead.
///
/// # This was `!matches!(frame, StillThereIdle)`, and that is a bug (AMUX-3870)
///
/// Negating ONE variant of FOUR sends the other three to Confirmed. Two belong
/// there. The third is [`FrameRead::NoUi`], whose own doc says "NOT
/// \"submitted\" (AC-271)" — so the variant documented as not-submitted was
/// reported as submitted, at the very site the retry loop's own `NoUi` arm
/// exists to prevent. That arm carries the incident: a schedule fired into a
/// container that was still waking, send reported sent, `_run_schedule`
/// recorded ok, and the worker never ran. Nine workers across three customer
/// envs (amux-cloud, 2026-08-06). The loop refused to claim it; the
/// fall-through claimed it anyway.
///
/// THE DEFECT IS THE SHAPE, NOT THE OVERSIGHT. AC-271 *added* `NoUi` to the
/// enum, and a negative match silently absorbs every variant added after it is
/// written — no compiler error, no test, and the new variant lands on whichever
/// side the author of the negation never considered. Matching exhaustively is
/// what makes the next addition fail to compile here so a human decides.
pub(crate) fn final_frame_confirms(frame: FrameRead) -> bool {
    match frame {
        // The composer is drawn and no longer holds our text: it went in.
        FrameRead::Cleared => true,
        // A running turn cannot acknowledge text still in its input box.
        FrameRead::StillThereGenerating => false,
        // We cannot read our own message back, so the frame proves nothing in
        // either direction. Defer to the durable record.
        FrameRead::NoUi => false,
        // Sitting in an idle composer: nothing is going to submit it.
        FrameRead::StillThereIdle => false,
        // A collapsed paste is something UNSUBMITTED in a painted composer.
        // Never a confirmation, whatever else is done about it.
        FrameRead::CollapsedPaste => false,
    }
}

/// A repaint may briefly release input before drawing it again. Confirmation
/// requires consecutive clear observations, including the final fallback read.
pub(super) fn observe_submission_frame(frame: FrameRead, cleared_once: &mut bool) -> bool {
    let clear = final_frame_confirms(frame);
    let confirmed = clear && *cleared_once;
    *cleared_once = clear;
    confirmed
}

pub(crate) fn read_frame(raw: &str, tail_sq: &str) -> FrameRead {
    let state = composer_state(raw);
    // No composer, or a composer that is not this lane's (the background
    // manager): we cannot read our own message back, so we assert nothing.
    if matches!(
        state,
        ComposerState::NotVisible | ComposerState::BackgroundManager
    ) {
        return FrameRead::NoUi;
    }
    // A COLLAPSED PASTE HIDES OUR OWN MESSAGE (AMUX-3876).
    //
    // Claude Code renders a large or multi-line paste as `[Pasted text #54 +8
    // lines]`. The real text is not in the frame, so the `contains(tail_sq)`
    // test below cannot find it and falls to `Cleared` — which means SUBMITTED.
    // The message is sitting in the box, and the sender is told it went.
    //
    // Live specimen: paid-social -> gtm-playbooks at 13:15:41, recorded
    // `submit_verdict = confirmed`, and the lane still held
    // `[Pastedtext#54+8lines]` unsubmitted fifty minutes later. Not rare by
    // construction either: `must_paste` chooses this path whenever the lane is
    // generating OR the text is over 400 chars, which is most inter-worker
    // traffic.
    //
    // `NoUi` is the honest verdict and its doc already says exactly this: "we
    // cannot read our own message back, so we assert nothing". It routes to the
    // durable JSONL check (AMUX-3870), which CAN tell a landed message from a
    // stranded one, instead of guessing from a frame that is hiding the answer.
    //
    // Deliberately not `StillThereIdle`: that asserts the text IS ours, and the
    // TUI has hidden the content that would prove it. `ghost_rescue` reaches the
    // same conclusion from the other side and refuses to submit on a guess —
    // this is the same refusal, one layer earlier, where it can still be
    // reported to the sender rather than only logged.
    if state.typed().is_some_and(is_collapsed_paste) {
        return FrameRead::CollapsedPaste;
    }
    // Only REAL input counts as "still there". A dim suggestion that happens to
    // repeat our text is not our message sitting unsent — and treating it as
    // one would make the verifier press Escape+Enter and re-submit a message
    // that already landed.
    let still_there = state.typed().map(|p| {
        let p_sq: String = p.split_whitespace().collect();
        p_sq.contains(tail_sq)
    }).unwrap_or(false);
    if !still_there {
        return FrameRead::Cleared;
    }
    if detect_claude_status(raw) == "active" {
        FrameRead::StillThereGenerating
    } else {
        FrameRead::StillThereIdle
    }
}

/// The (ok, message) a send reports for a given verdict. Pure, so the contract
/// "a message we could not confirm is NEVER reported as sent" is asserted
/// directly instead of inferred from a live pane.
/// The durable submission verdict for a send, derived from the outcome string
/// `send_outcome` produced (AMUX-2643).
///
/// Derived from the message rather than threaded as a value because
/// `send_text` returns `(bool, String)` to a long list of callers, and widening
/// that signature to carry a third field would touch every one of them for a
/// column. The cost of deriving is drift: someone edits an outcome string and
/// the mapping silently starts returning None. That is paid for by
/// `every_send_outcome_maps_to_a_verdict`, which enumerates every
/// (Submission, generating, retried) combination through `send_outcome` and
/// fails if any of them stops classifying — so the strings and this function
/// cannot separate without a red test.
///
/// Returns None only for inputs that are not send outcomes at all (the steering
/// deliverer, schedules). None means "not verified", never "failed".
pub(crate) fn submit_verdict_of(msg: &str) -> Option<&'static str> {
    let m = msg.trim();
    if matches!(m, "sent (waiting for in-flight boot)" | "sent (auto-woke)") {
        return None;
    }
    if m.starts_with("not submitted") {
        return Some("stuck");
    }
    // Order matters: a retry that SUCCEEDED is still a success, but it must not
    // be smoothed into a clean send — the dropped Enter is the countable signal
    // that this lane's keystroke path is failing.
    if m.contains("on retry") {
        return Some("retried");
    }
    if m.contains("could not be verified") || m == "unverified" {
        return Some("unverified");
    }
    if m.starts_with("sent") {
        return Some("confirmed");
    }
    // "queued (steering) — ..." and friends: nothing was submitted yet, so
    // there is no verdict to record. It stays None: no deliverer stamps one
    // later, despite what this comment used to promise (AMUX-3541).
    None
}

pub(crate) fn send_outcome(sub: Submission, generating: bool, retried: bool) -> (bool, String) {
    match sub {
        Submission::Confirmed if generating && retried => (
            true,
            "sent (queued while generating, submitted on retry)".into(),
        ),
        Submission::Confirmed if generating => (true, "sent (queued while generating)".into()),
        // A retry SUCCEEDED, which is not the same as a clean send: the first
        // Enter was dropped. Callers and the request log see the difference, so
        // "the keystroke path is failing on this lane" is countable instead of
        // being smoothed into a success.
        Submission::Confirmed if retried => {
            (true, "sent (Enter was dropped; submitted on retry)".into())
        }
        Submission::Confirmed => (true, "sent".into()),
        Submission::Stuck if generating => (
            false,
            "not submitted — text is sitting in the input box (mid-turn Enter was not accepted)"
                .into(),
        ),
        Submission::Stuck => (
            false,
            "not submitted — text is sitting in the input box (autocomplete popup ate the Enter?)"
                .into(),
        ),
        // Honest third state (ethos rule 3): the composer could not be read, so
        // we assert neither success nor failure. `ok` stays true so a caller
        // does not double-send; the message says exactly what is not known and
        // send_post turns it into submitted=null / submission="unverified".
        Submission::Unverified => (
            true,
            "sent (keys delivered; submission could not be verified — no input box was drawn)"
                .into(),
        ),
    }
}

/// RFC3339 / ISO-8601 (`...Z` or `+00:00`) → unix seconds. Kept local: the
/// only consumer is the submission gate, and a wrong parse there must fail
/// CLOSED (None → no evidence) rather than manufacture a timestamp.
pub(super) fn parse_iso8601(s: &str) -> Option<f64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T')?;
    let mut y = date.splitn(3, '-');
    let (yy, mm, dd): (i64, i64, i64) = (
        y.next()?.parse().ok()?,
        y.next()?.parse().ok()?,
        y.next()?.parse().ok()?,
    );
    // Trailing zone: Z, +HH:MM or -HH:MM.
    let (time, off_s) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0i64)
    } else if let Some(i) = rest.rfind(['+', '-']) {
        let (t, z) = rest.split_at(i);
        let sign = if z.starts_with('-') { -1 } else { 1 };
        let z = &z[1..];
        let (zh, zm) = z.split_once(':').unwrap_or((z, "0"));
        (
            t,
            sign * (zh.parse::<i64>().ok()? * 3600 + zm.parse::<i64>().ok()? * 60),
        )
    } else {
        (rest, 0)
    };
    let mut tp = time.splitn(3, ':');
    let hh: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec: f64 = tp.next().unwrap_or("0").parse().ok()?;
    // days from civil (Howard Hinnant's algorithm) — no chrono in this crate.
    let yy2 = if mm <= 2 { yy - 1 } else { yy };
    let era = if yy2 >= 0 { yy2 } else { yy2 - 399 } / 400;
    let yoe = yy2 - era * 400;
    let doy = (153 * (if mm > 2 { mm - 3 } else { mm + 9 }) + 2) / 5 + dd - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + hh * 3600 + mi * 60 - off_s) as f64 + sec)
}

/// What the evidence says about a just-sent message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Submission {
    /// Positively observed as submitted (composer released it, or the JSONL
    /// has it stamped after this send began).
    Confirmed,
    /// Our text is STILL sitting in the input box with no evidence of
    /// submission — this is the AMUX-2629 failure, and callers must NOT
    /// report success.
    Stuck,
    /// Could not tell (no UI drawn yet, capture failed, pane torn). Biased to
    /// "do not double-send" — the caller reports the uncertainty rather than
    /// claiming either outcome.
    Unverified,
}

/// Watches the worker's own transcript for a message just sent. Its line there is
/// the proof the slower screen checks stand in for, so it ends them at once.
pub(super) struct TranscriptWatch<'a> {
    pub(super) name: &'a str,
    pub(super) text: &'a str,
    pub(super) since: f64,
    pub(super) path: Option<PathBuf>,
    pub(super) len: u64,
}

impl<'a> TranscriptWatch<'a> {
    pub(super) fn new(name: &'a str, text: &'a str, since: f64) -> Self {
        Self { name, text, since, path: (since > 0.0).then(|| session_jsonl_path(name)).flatten(), len: 0 }
    }

    /// Up to `ms`, reading the file only when it grew. Waits the full time when
    /// there is no transcript, so the screen checks keep their pace.
    pub(super) async fn landed_within(&mut self, ms: u64) -> bool {
        let until = tokio::time::Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(len) = self.path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()) {
                if len != self.len {
                    self.len = len;
                    if jsonl_submission_since(self.name, self.text, self.since) {
                        return true;
                    }
                }
            }
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            sleep_ms((left.as_millis() as u64).clamp(1, 25)).await;
        }
    }
}

/// Confirm a just-sent message actually SUBMITTED (py:25421 `_verify_submitted`).
///
/// `send-keys` succeeding only means the keystrokes reached the pane. An
/// autocomplete picker (opened by an @mention) can swallow the Enter, and — the
/// AMUX-2629 specimen — a mid-turn Enter can simply not register, leaving the
/// message unsent in the input box while the API reports "sent" and the
/// steering queue dequeues it. That is the "steering queue clears without
/// delivering" bug.
///
/// Returns `Confirmed` once the input prompt no longer holds our text. If it
/// still does AND the session is idle, retry bare Enter. Picker-shaped text
/// uses bracketed paste, so no autocomplete needs closing here. Escape can
/// interrupt a just-accepted turn before its spinner/transcript is visible and
/// restore the input after we have falsely reported submission.
pub(super) async fn verify_submitted(
    name: &str,
    text: &str,
    sent_at: f64,
    retry_keys: bool,
) -> (Submission, bool) {
    let mut retried = false;
    // Compare space-insensitively: the input box hard-wraps long messages at
    // the pane width, splitting the tail across visual lines at arbitrary
    // points.
    let tail_sq = send_tail_squashed(text);
    if tail_sq.is_empty() {
        return (Submission::Confirmed, retried);
    }
    let mut cleared_once = false;
    let mut stuck_looks = 0;
    let mut no_ui_looks = 0;
    let mut watch = TranscriptWatch::new(name, text, sent_at);
    for _ in 0..5 {
        if watch.landed_within(300).await {
            crate::api::send_profile::mark("transcript_confirmed");
            return (Submission::Confirmed, retried);
        }
        let raw = tmux_capture(name, 25).await;
        let frame = read_frame(&raw, &tail_sq);
        let confirmed = observe_submission_frame(frame, &mut cleared_once);
        match frame {
            // NO INPUT BOX AT ALL IS "NOT READY", NOT "SUBMITTED" (AC-271). A
            // successful submit leaves the composer rendered and EMPTY — the ❯
            // line is still there. So the absence of any ❯/› means Claude Code
            // has not drawn its UI yet, which on a cold session is normal for
            // several seconds; two "clear looks" 0.3s apart inside that window
            // would report success while the text renders into the box
            // AFTERWARDS and sits there. Measured 2026-08-06 (amux-cloud): a
            // schedule fired into a container that was still waking, send
            // reported "sent", _run_schedule recorded ok, and the worker never
            // ran — 9 workers across 3 customer envs.
            FrameRead::NoUi => {
                no_ui_looks += 1;
                // THE 12 IS UNREACHABLE AND THE COMMENT OVERSTATED THE GRACE
                // (AMUX-3870). `continue` goes back to `for _ in 0..5`, so each
                // NoUi look SPENDS an iteration and this counter can never pass
                // 5. The branch below it is dead code, and the real cold-start
                // window is ~3s (300ms at the loop top plus 300ms here, five
                // times) rather than the ~4s more this line used to claim on top
                // of the loop's own.
                //
                // Left at 12 deliberately rather than "corrected" to 5: the
                // number a reader should see is the one the author INTENDED,
                // and lowering it would encode the cap as the design. Whether
                // to actually give a cold Claude Code its 12 looks is a timing
                // change on every send in the fleet and wants its own
                // measurement, so it stays on the card and not in this fix.
                //
                // What made it dangerous was never the short window; it was
                // what waited at the end of it. That is fixed below: falling
                // out of this loop no longer reports NoUi as submitted.
                if no_ui_looks <= 12 {
                    sleep_ms(300).await;
                    continue;
                }
                // UI never appeared — do NOT claim this submitted. An "ok" that
                // means "typed into nothing" is what let 9 dead triggers read as
                // successful runs.
                return (Submission::Unverified, retried);
            }
            FrameRead::Cleared => {
                // Looks submitted — but right after a Claude restart the typed
                // text can render into the box AFTER our first look (keystrokes
                // buffered through boot), so one clear look is not proof.
                // Require two.
                //
                // TWO IS NOT ENOUGH EITHER (AMUX-5090, 2026-09-24, wingtip
                // MSG-68747). Claude Code can ACCEPT Enter, CLEAR the composer,
                // fail internally (model not ready after a /model swap, or @-path
                // file reference error), and RESTORE the text to the composer.
                // The round-trip takes 200-800ms. Two clear reads 300ms apart
                // fit inside that window and both see the empty composer while
                // the restoration is in flight. The third read, 300ms later,
                // catches it if it happened.
                //
                // Corroborate with the durable JSONL: a real submission writes
                // the user message there before the first tool call. If two
                // frame reads say Cleared but the JSONL has no record, something
                // accepted the Enter and then unwound it.
                //
                // THE TRANSCRIPT SPEAKS FIRST WHEN IT CAN (2026-12-09). The
                // extra reads and cool-off cost ~900 ms of fixed sleeps on
                // every send, and the owner saw messages "stuck for a while".
                // They exist for an Enter that clears and unwinds, which
                // writes no user record. So the record since the send is
                // checked on the first Cleared read; when it is not there
                // yet, the frame checks below run as before.
                if !confirmed && sent_at > 0.0
                    && (jsonl_submission_since(name, text, sent_at) || muse_user_intent_since(name, text, sent_at))
                {
                    tracing::debug!(session = %name, verdict = "confirmed_by_transcript_first_clear",
                        measured = true, n_considered = 1, "send confirmed by the transcript on the first cleared frame");
                    crate::api::send_profile::mark("transcript_confirmed");
                    return (Submission::Confirmed, retried);
                }
                if confirmed {
                    // Cool-off: two more frame reads to catch restorations
                    // up to ~900ms (200-800ms measured range).
                    if watch.landed_within(300).await {
                        return (Submission::Confirmed, retried);
                    }
                    let raw2 = tmux_capture(name, 25).await;
                    let frame2 = read_frame(&raw2, &tail_sq);
                    if final_frame_confirms(frame2) {
                        let jsonl_ok = sent_at > 0.0
                            && (jsonl_submission_since(name, text, sent_at)
                                || muse_user_intent_since(name, text, sent_at));
                        if jsonl_ok {
                            return (Submission::Confirmed, retried);
                        }
                        // Frame says Cleared but JSONL has no record yet.
                        // One more read at the tail of the measured window
                        // before trusting the frame alone.
                        if watch.landed_within(300).await {
                            return (Submission::Confirmed, retried);
                        }
                        let raw3 = tmux_capture(name, 25).await;
                        let frame3 = read_frame(&raw3, &tail_sq);
                        if !final_frame_confirms(frame3) {
                            tracing::warn!(
                                session = %name,
                                cool_off_frame = ?frame3,
                                verdict = "cleared_then_restored_late",
                                "three Cleared reads followed by late text \
                                 restoration (>600ms); JSONL had no record (AMUX-5090)"
                            );
                            cleared_once = false;
                            continue;
                        }
                        // Four Cleared reads with no JSONL: trust the frame,
                        // but WARN so sweeps can detect patterns.
                        tracing::warn!(
                            session = %name,
                            verdict = "confirmed_frame_only",
                            "four Cleared reads confirm submission; JSONL has no \
                             record yet (lag or session without transcript)"
                        );
                        // AND KEEP WATCHING (The owner 2026-09-24 12:26, amux-helper:
                        // "i just sent something ... and its in unsubmitted text").
                        // Every trailing-@-mention send that day ended here, and
                        // Claude Code put the text back AFTER these reads, so the
                        // message sat unsubmitted while amux had said "sent".
                        // Widening the window chases timing; instead, for 90s,
                        // confirm by the transcript or, if the exact message is
                        // back in the box at idle, press Enter again (the manual
                        // Enter that fixed the morning's incidents).
                        spawn_direct_draft_idle_submit(name, text, sent_at, 90.0);
                        return (Submission::Confirmed, retried);
                    }
                    // The composer has text again: the submission was rolled
                    // back. Fall through to the stuck path.
                    tracing::warn!(
                        session = %name,
                        cool_off_frame = ?frame2,
                        verdict = "cleared_then_restored",
                        "two Cleared reads followed by text restoration; \
                         the Enter was accepted and then unwound (AMUX-5090)"
                    );
                    cleared_once = false;
                }
                continue;
            }
            // The native queue clears the composer after accepting Enter.
            // While our text remains, require transcript evidence or let the
            // caller retry bare Enter. Never Escape into a running turn, even
            // when generation began after the send's initial idle snapshot.
            FrameRead::StillThereGenerating => {}
            FrameRead::StillThereIdle => {}
            // TREATED AS "still there", because it IS (AMUX-3880). The composer
            // is painted and holding something unsubmitted; the text is merely
            // hidden behind the TUI's chip. Falling through here is the whole
            // fix: the Escape+Enter retry lives below, and the previous
            // `NoUi` mapping waited instead of reaching it, so a pasted message
            // was correctly reported stuck and then left in the box.
            //
            // Ownership is provable at THIS site and only at this site: the
            // send lock is held from paste through verify, and we pasted
            // seconds ago. `ghost_rescue` cannot make that claim and correctly
            // does not try.
            //
            // COLLAPSED PASTE GETS A LONGER JSONL WAIT (chaos-test finding,
            // 2026-09-24). The frame hides the actual text, so `read_frame`
            // can never return Cleared for a collapsed paste that was accepted
            // (it transitions directly from CollapsedPaste to NoUi/Cleared as
            // Claude processes the turn). If JSONL writing lags by >~1.5s (the
            // normal stuck_looks window), the code would retry Enter on a
            // message the agent already accepted. Give JSONL 3 extra seconds
            // when the dominant signal is CollapsedPaste.
            FrameRead::CollapsedPaste => {
                if sent_at > 0.0 {
                    sleep_ms(500).await;
                    if jsonl_submission_since(name, text, sent_at)
                        || muse_user_intent_since(name, text, sent_at)
                    {
                        return (Submission::Confirmed, retried);
                    }
                }
            }
        }
        // ONE stuck look is not proof either: for ~1s after a successful submit
        // the pane still shows the echoed text and no spinner yet (worse during
        // a resize repaint), which reads exactly like "stuck + idle". Acting on
        // that single torn look sent Escape — INTERRUPTING the just-started turn,
        // which restores the message into the input box — then Enter, RESUBMITTING
        // it (ts-gke duplicate, 2026-07-13, copies 1.65s apart).
        stuck_looks += 1;
        if stuck_looks < 2 {
            continue;
        }
        // Durable evidence beats the pane: the conversation JSONL gets the user
        // message appended at submission. If it is there stamped after this send
        // began, it submitted and the pane read is a repaint lie.
        if sent_at > 0.0
            && (jsonl_submission_since(name, text, sent_at)
                || muse_user_intent_since(name, text, sent_at))
        {
            return (Submission::Confirmed, retried);
        }
        let active_now = detect_claude_status(&raw) == "active";
        if !retry_keys || active_now {
            if active_now {
                tracing::warn!(session = %name, verdict = "generating_composer_unsubmitted",
                    "send: repeated captures still hold this message in the running worker's composer without a submission receipt");
            }
            return (Submission::Stuck, retried);
        }
        // Literal/paste delivery has already avoided autocomplete. Never
        // interrupt a turn which accepted the first Enter but has not painted
        // its active footer yet; bare Enter can submit/queue our pending text.
        send_key(name, "Enter").await;
        // A retry is EVIDENCE THE SEND PATH FAILED, not a routine step, so it
        // is logged at WARN and reported back to the caller (`retried` in the
        // send response). A silent retry would hide exactly the signal that
        // says "the keystroke path is dropping Enters on this lane".
        retried = true;
        tracing::warn!(
            session = %name, retry_mode="enter", verdict="submission_enter_retry",
            "send: Enter did not submit — retried without interrupting the worker"
        );
        stuck_looks = 0;
    }
    if cleared_once {
        sleep_ms(300).await;
    }
    let raw = tmux_capture(name, 25).await;
    if observe_submission_frame(read_frame(&raw, &tail_sq), &mut cleared_once) {
        // Same two-read cool-off as the in-loop Cleared path (AMUX-5090).
        sleep_ms(300).await;
        let raw2 = tmux_capture(name, 25).await;
        let frame2 = read_frame(&raw2, &tail_sq);
        if final_frame_confirms(frame2) {
            let jsonl_ok = sent_at > 0.0
                && (jsonl_submission_since(name, text, sent_at)
                    || muse_user_intent_since(name, text, sent_at));
            if !jsonl_ok && sent_at > 0.0 {
                sleep_ms(300).await;
                let raw3 = tmux_capture(name, 25).await;
                let frame3 = read_frame(&raw3, &tail_sq);
                if !final_frame_confirms(frame3) {
                    tracing::warn!(
                        session = %name,
                        cool_off_frame = ?frame3,
                        verdict = "cleared_then_restored_post_loop_late",
                        "post-loop: late text restoration after >600ms (AMUX-5090)"
                    );
                } else {
                    tracing::warn!(
                        session = %name,
                        verdict = "confirmed_frame_only_post_loop",
                        "four Cleared reads confirm post-loop; JSONL has no record yet"
                    );
                    return (Submission::Confirmed, retried);
                }
            } else {
                return (Submission::Confirmed, retried);
            }
        } else {
            tracing::warn!(
                session = %name,
                cool_off_frame = ?frame2,
                verdict = "cleared_then_restored_post_loop",
                "post-loop Cleared reads followed by text restoration (AMUX-5090)"
            );
        }
    }
    // Last resort before reporting a failure (which makes callers re-send):
    // trust the durable JSONL record over a possibly-torn final frame.
    //
    // This is also why routing `NoUi` here is safe rather than merely stricter.
    // A re-send now happens only when the message is genuinely absent from the
    // durable record, which is precisely when re-sending is the right move; the
    // old path traded that for a silent drop.
    if sent_at > 0.0
        && (jsonl_submission_since(name, text, sent_at)
            || muse_user_intent_since(name, text, sent_at))
    {
        (Submission::Confirmed, retried)
    } else {
        (Submission::Stuck, retried)
    }
}

/// Per-session send lock (py:25432's `_get_send_lock`). Two choreographies
/// typing into one pane interleave into garbage, and — the reason this landed
/// with AMUX-2629 — the ghost-rescue sweep must never fire an Enter into a pane
/// a send is mid-way through typing: that Enter would submit a half-typed
/// message. Separate from `session_op_lock` on purpose: a send must not queue
/// behind a 60s start choreography.
pub(crate) fn session_send_lock(name: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::Mutex<
        Option<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::Mutex::new(None);
    let mut g = LOCKS.lock().unwrap();
    g.get_or_insert_with(std::collections::HashMap::new)
        .entry(name.to_string())
        .or_default()
        .clone()
}

/// Does this lane have a STRUCTURED PROTOCOL path, where delivery is an ACK
/// instead of a keystroke we hope lands?
///
/// Today the honest answer is `false` for every interactive lane, and the
/// reason is structural rather than a missing wire-up:
/// `opencode::structured::StructuredCliProtocol` runs `claude --print` — one
/// prompt, one child process, no stdin session — so its own
/// `deliver_message` returns `Rejected` for exactly the mid-turn case that
/// dropped the owner's message on 2026-08-09. It hosts orchestrator WORKERS, not
/// the `~/.amux/sessions/*.env` fleet the send verb addresses, and on this
/// machine at the time of writing `_amux_sessions` held 0 live rows.
///
/// It is a function, not a constant, so the day an interactive lane IS
/// Every registered, non-archived lane, whatever backend hosts it.
///
/// ONE enumeration for the whole process: `keystroke_lanes` below is a FILTERED
/// view of this, and the board-drive sweep takes it unfiltered. Two independent
/// dir-walks would be two predicates that drift, and a lane visible to one loop
/// and invisible to the other is precisely how a fleet-wide job silently stops
/// covering part of the fleet.
pub(crate) fn all_lane_names() -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(sessions_dir()) else {
        return vec![];
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("env"))
        .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(String::from))
        .collect();
    names.sort();
    names.retain(|n| {
        let cfg = parse_env(n);
        cfg.get("CC_ARCHIVED") != Some("1")
            && cfg.get("CC_PAUSED") != Some("1")
    });
    names
}

/// [`queue_boot_prompt_with_id`] for a caller that records no Messages row.
pub(super) async fn queue_boot_prompt(state: &AppState, name: &str, text: &str, origin: SendOrigin) -> (bool, String) {
    queue_boot_prompt_with_id(state, name, text, origin, &mut None).await
}

/// A deferred boot prompt is durable input, not a confirmed submission.
/// `queue_id` names the queued row, so the send's Messages row is linked to it
/// and reads delivered, or removed, when the row is.
pub(super) async fn queue_boot_prompt_with_id(
    state: &AppState,
    name: &str,
    text: &str,
    origin: SendOrigin,
    queue_id: &mut Option<String>,
) -> (bool, String) {
    // Empty input is a control probe, never future model work. In particular,
    // a startup picker cannot consume a suggested prompt that does not exist.
    if text.trim().is_empty() {
        return (true, "no suggestion found".into());
    }
    use sha2::Digest;
    let start = meta_i64(&load_meta(name), "last_started");
    let identity = hex::encode(sha2::Sha256::digest(text.as_bytes()));
    let id = format!("boot-delivery:{name}:{start}:{origin:?}:{identity}");
    let guard = if origin == SendOrigin::Owner {
        ""
    } else {
        "auto-deliver"
    };
    match steer_enqueue_idempotent_report(state, name, text, guard, "", &id).await {
        Ok(row) => {
            tracing::info!(
                session = name,
                delivery_id = row.id,
                measured = true,
                n_considered = 1,
                verdict = "boot_delivery_queued",
                "exact boot prompt retained for the single durable delivery claimant"
            );
            *queue_id = Some(row.id);
            (
                true,
                "queued (steering) — waiting for fresh boot readiness".into(),
            )
        }
        Err(error) => (false, error.into()),
    }
}

/// Who a person's request names as the author of the message it carries: the
/// verified member, else the owner's email header, else "" (the owner).
pub(crate) fn owner_message_author(headers: &HeaderMap) -> String {
    super::super::org::local_member_actor(headers)
        .or_else(|| headers.get("x-amux-user-email").and_then(|v| v.to_str().ok()))
        .unwrap_or("")
        .to_string()
}

pub(super) const LAUNCH_PROMPT: &str = "launch_prompt";

/// How long a one-step launch may take to reach the CLI before it is a failure.
pub(super) const ONE_STEP_LIMIT: Duration = Duration::from_secs(30);
/// Waits between tries when tmux does not answer: a stall under load passes.
pub(super) const START_RETRY_SECS: [u64; 6] = [1, 2, 4, 8, 15, 30];

/// The whole start of a fresh terminal as one script (owner, 2026-12-22: "figure out
/// why it takes so long to boot up a terminal"). The step-by-step start asks tmux
/// about 45 questions and types each setup line; on a loaded Mac that was 45 s to
/// a prompt a person gets in one. tmux runs this file as the pane's process:
/// secrets, profile, scope, the CLI, then the shell the owner is left in. It
/// removes itself first, so no secret outlives its read.
pub(super) struct OneStep<'a> {
    pub(super) script: &'a std::path::Path,
    pub(super) receipt: &'a std::path::Path,
    pub(super) secrets_before: &'a [(String, String)],
    pub(super) setup: &'a str,
    pub(super) secrets_after: &'a [(String, String)],
    pub(super) drop_api_key: bool,
    pub(super) launch: &'a str,
    /// Run when the saved conversation cannot be resumed (the CLI exits at once).
    pub(super) fresh: Option<&'a str>,
    pub(super) shell: &'a str,
    /// The CLI runs inside a customer boundary: its terminal closes with it. The shell that stays open for
    /// everyone else is outside the boundary, and a message typed into it would be a command there.
    pub(super) sealed: bool,
}

/// A random (version 4) UUID, the form `claude --session-id` takes.
pub(super) fn new_conversation_id() -> String {
    let (a, b) = (ulid::Ulid::new().random(), ulid::Ulid::new().random());
    let v = ((a << 64) | (b & u128::from(u64::MAX))) & !(0xf << 76) & !(0x3 << 62) | (0x4 << 76) | (0x2 << 62);
    let h = format!("{v:032x}");
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

pub(super) fn one_step_script(p: &OneStep<'_>) -> String {
    use std::fmt::Write as _;
    let mut out = format!("rm -f -- {}\nHISTFILE=/dev/null\n", sh_quote(&p.script.to_string_lossy()));
    for (k, v) in p.secrets_before {
        let _ = writeln!(out, "export {k}={}", sh_quote(v));
    }
    let _ = writeln!(out, "{}", p.setup);
    for (k, v) in p.secrets_after {
        let _ = writeln!(out, "export {k}={}", sh_quote(v));
    }
    if p.drop_api_key {
        out.push_str("unset ANTHROPIC_API_KEY\n");
    }
    let _ = writeln!(out, "printf 1 > {}", sh_quote(&p.receipt.to_string_lossy()));
    match p.fresh {
        Some(fresh) => {
            let _ = writeln!(out, "_amux_t=$SECONDS\nif ! {{ {}; }} && [ $((SECONDS - _amux_t)) -lt 8 ]; then\n  echo 'The saved conversation could not be resumed, so this is a new one.'\n  {}\nfi\nunset _amux_t", p.launch, fresh);
        }
        None => {
            let _ = writeln!(out, "{}", p.launch);
        }
    }
    let _ = if p.sealed { writeln!(out, "exit") } else { writeln!(out, "exec {}", sh_quote(p.shell)) };
    out
}

/// Start again while tmux does not answer. One stall used to leave the terminal
/// stopped for good, its request in a queue nothing read (owner, 2026-12-22).
pub(crate) async fn start_until_tmux_answers(caller: &'static str, state: &AppState, name: &str, prompt: &str) -> (bool, String) {
    let mut last = (false, String::new());
    for (n, wait) in std::iter::once(0).chain(START_RETRY_SECS).enumerate() {
        if !prompt.is_empty() {
            update_meta(name, &[(LAUNCH_PROMPT, json!(prompt))]);
        }
        if wait > 0 {
            // A server that restarts during the wait runs this start again, prompt and all.
            let _pending = StartInProgress::begin(name);
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
        last = start_session_as(caller, state, name, "", false).await;
        if last.0 || !tmux_stalled(&last.1) {
            break;
        }
        tracing::warn!(session = name, attempt = n + 1, detail = %last.1, measured = true, n_considered = 1,
            verdict = "terminal_start_retry", "tmux did not answer a terminal's start; trying again");
    }
    last
}

pub(super) fn tmux_stalled(detail: &str) -> bool {
    detail == TMUX_UNANSWERED_START || detail == TMUX_TIMED_OUT || detail.starts_with(ONE_STEP_UNCONFIRMED)
}
pub(super) const TMUX_TIMED_OUT: &str = "tmux not found or timed out";
pub(super) const ONE_STEP_UNCONFIRMED: &str = "the terminal did not reach its CLI";

/// The prompt this start opens the CLI with, removed so no later start repeats it.
pub(super) fn take_launch_prompt(name: &str) -> String {
    let mut meta = load_meta(name);
    let p = meta_str(&meta, LAUNCH_PROMPT);
    if !p.is_empty() {
        meta.remove(LAUNCH_PROMPT);
        save_meta(name, &meta);
    }
    p
}

/// Start a new Claude terminal already working on `prompt` (`claude -- "<prompt>"`),
/// as a person would. The boot queue typed it in 63 s after the start on a
/// loaded host, over an empty prompt (owner, 2026-12-22). A start that fails
/// puts the prompt in that queue, so it is never lost.
pub(crate) async fn start_with_prompt(state: &AppState, name: &str, prompt: &str, author: &str) -> (bool, String) {
    // The ledger row and the launch do not wait for each other: under load the row
    // alone took 6 s, and the CLI had not been asked for yet.
    let (_, (ok, detail)) = tokio::join!(
        cmd_hist_record_full(state, name, prompt, "user", author, true, DeliveryMeta::direct()),
        start_until_tmux_answers("api-create", state, name, prompt),
    );
    if !ok {
        take_launch_prompt(name);
        let (queued, why) = queue_boot_prompt(state, name, prompt, SendOrigin::Owner).await;
        tracing::warn!(session = name, queued, %why, %detail, measured = true, n_considered = 1, verdict = "launch_prompt_queued",
            "the terminal did not start with its prompt; the prompt waits in the queue for the next start");
    }
    (ok, detail)
}

/// The owner's FIRST instruction to a worker, from the create modal, the
/// outcome planner or `/start`: queued for boot delivery AND recorded in the
/// Messages ledger as the owner's message.
///
/// One function for every entry because two entries drifted. `/start` learned
/// to record its prompt; `POST /api/sessions` (the "describe an outcome"
/// create) only queued it, so the worker had no `cmd_history` row,
/// `last_human_ts` stayed 0, and the dashboard's "Last message from me" sort
/// put the worker you had just started below every lane you had ever messaged
/// (ha-bed-lights, 2026-11-24). The steering claimant stays the sole deliverer;
/// this row is the record, written only once the queue accepted the prompt.
pub(crate) async fn queue_owner_start_prompt(
    state: &AppState,
    name: &str,
    prompt: &str,
    author: &str,
    via: &'static str,
) -> (bool, String) {
    let queued = queue_boot_prompt(state, name, prompt, SendOrigin::Owner).await;
    if !queued.0 || prompt.trim().is_empty() {
        return queued;
    }
    cmd_hist_record_full(
        state,
        name,
        prompt,
        "user",
        author,
        true,
        DeliveryMeta::queued(now_i64() * 1000),
    )
    .await;
    tracing::info!(
        session = %name,
        via,
        chars = prompt.chars().count(),
        measured = true,
        n_considered = 1,
        verdict = "start_prompt_queued_and_attributed",
        "create-time prompt entered the durable Messages ledger before worker boot"
    );
    queued
}

pub(super) async fn queue_start_prompt(state: AppState, name: String, text: String, origin: SendOrigin) {
    let (ok, error) = queue_boot_prompt(&state, &name, &text, origin).await;
    if !ok {
        tracing::warn!(session=name,%error,measured=true,n_considered=1,verdict="boot_delivery_enqueue_failed","boot prompt was not accepted into durable delivery");
    }
}

pub(super) fn boot_frame_fingerprint(raw: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(strip_ansi(raw).as_bytes()))
}
pub(super) fn fresh_boot_frame(raw: &str, previous: &str, fresh_launch: bool) -> bool {
    !raw.is_empty()
        && agent_ui_visible(&strip_ansi(raw))
        && !at_resume_picker(&strip_ansi(raw))
        && pane_is_at_boundary(raw)
        && composer_state(raw).typed().is_none()
        && (fresh_launch || boot_frame_fingerprint(raw) != previous)
}

pub(super) fn boot_delivery_held(
    raw: &str,
    previous: &str,
    pending: bool,
    fresh_launch: bool,
    starting: bool,
    legacy_boot: bool,
) -> bool {
    starting || legacy_boot || (pending && !fresh_boot_frame(raw, previous, fresh_launch))
}

/// Which delivery mode a send takes: `true` = tmux paste-buffer, `false` =
/// `send-keys -l` (typing).
///
/// Pure, and separated from `send_text_inner` on purpose. The decision
/// otherwise sits in the middle of a ~400-line async fn that needs a live tmux
/// pane to reach, which is precisely the shape that ships untested — and this
/// one shipped wrong (AMUX-2909: short text typed into a generating lane, the
/// mode measured as lossy 1/1).
/// Split a message that starts with a slash command into the command token
/// with its following space (typed) and the rest (pasted). `None` for anything
/// else, including a lone command with no argument and a path like `/Users/x`.
pub(crate) fn slash_command_split(text: &str) -> Option<(&str, &str)> {
    let t = text.trim_start();
    let body = t.strip_prefix('/')?;
    let end = body.find(char::is_whitespace)?;
    let cmd = &body[..end];
    if cmd.is_empty() || !cmd.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')) {
        return None;
    }
    let split = 1 + end + body[end..].chars().next().map(char::len_utf8).unwrap_or(0);
    let (prefix, rest) = t.split_at(split);
    (!rest.trim().is_empty()).then_some((prefix, rest))
}

pub(crate) fn must_paste(generating: bool, chars: usize, picker_shaped: bool) -> bool {
    // `generating` first because it is the one that was missing: mid-turn, paste
    // is the only mode measured as non-lossy, regardless of size or shape.
    generating || chars > 400 || picker_shaped
}

/// WHO is putting this text into the pane.
///
/// Exists because the isolation gate was one layer too high (AMUX-3764). It sat
/// on `steer_enqueue`, discriminating on a non-empty `guard`, which is correct
/// and complete FOR THE QUEUE. But `steer_enqueue` is not where text reaches a
/// pane — `send_text_inner` is — and three producers call that directly,
/// walking straight past the gate: `deliver_hot_config` (amux typing a slash
/// command into the lane), and the two channel notices in `channels.rs`.
///
/// Same opt-OUT shape as the guard, deliberately: `Automation` is what a caller
/// gets by thinking about it, and `Owner` has to be chosen. A new call site
/// cannot reach an isolated lane by forgetting something.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SendOrigin {
    /// A person acted: the send API, the deploy button, apply-instructions.
    Owner,
    /// amux decided on its own. Refused into an isolated lane.
    Automation,
}

/// Does the isolation gate refuse this send? `None` means it proceeds.
///
/// A PURE PREDICATE, AND THAT IS THE POINT (AMUX-3765). The check used to be
/// inline at the top of `send_text_inner`, which meant testing the ALLOWED
/// cases required calling `send_text` — and `send_text_inner`'s auto-wake path
/// STARTS A REAL SESSION for a lane that is not running. My own control
/// assertions in `an_isolated_lane_refuses_amux_automation_and_still_takes_the_
/// owners_send` therefore spawned two live Claude Code processes on the
/// production tmux socket (`amux-raw`, `amux-ordinary`, 16:14 on 2026-08-26),
/// in /private/tmp, on a Claude Max seat, and one of them ran a turn replying
/// to the literal string "owner text".
///
/// The refused cases were safe — they return before any side effect — so the
/// test looked fine and the damage was entirely in the CONTROLS, which exist to
/// prove the gate is not "refuse everything". A control that has to invoke the
/// side-effecting path to prove a negative is the wrong shape; assert the
/// decision, not the delivery.
/// Automated sends that exist only because of the board: the drive's pickup,
/// continue and needsyou nags, card-note relays, promise and owner-ask steers,
/// and the accountability "open a card for this" nag. A worker with every
/// Board tab switch off gets none of them (`board_lifecycle::board_unused`).
pub(crate) fn is_board_guard(guard: &str) -> bool {
    guard.starts_with("board")
        || matches!(guard, "promise-nudge" | "owner-ask" | "commit-nudge" | "accountability")
}

/// `Some(reason)` when `guard` is board automation and `name` has the board off.
/// Does an owner's send wait for the board dispatcher instead of going to the
/// worker? Only when the lane stages commands (`eligible`) and the sender did
/// not ask for no board (MSG-99658).
pub(crate) fn owner_send_staged(owner: bool, skip_board: bool, eligible: impl FnOnce() -> bool) -> bool {
    owner && !skip_board && eligible()
}

#[cfg(test)]
pub(super) mod isolated_card_note_tests {
    /// The board is not a way around isolation, in either direction, and an
    /// ordinary pair is the control.
    #[tokio::test]
    async fn a_card_note_never_crosses_an_isolated_workers_boundary() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let s = home.path().join("sessions");
        std::fs::create_dir_all(&s).unwrap();
        let on = "CC_TAGS=team\nAMUX_BOARD_FORCE_ADHERENCE=1\nCC_DIR=/tmp\n";
        std::fs::write(s.join("raw.env"), format!("{on}CC_ISOLATED=1\n")).unwrap();
        for n in ["a", "b"] { std::fs::write(s.join(format!("{n}.env")), on).unwrap(); }
        let store = crate::db::Store::open(&home.path().join("t.db")).unwrap();
        let store = std::sync::Arc::new(store);
        for guard in ["board-progress", "status-request", "task-callback:X-1", "board-overlap:c1"] {
            let out = super::steer_enqueue_store(&store, "a", "note", guard, "raw").await;
            assert!(matches!(&out, Err(e) if e.contains("sender is isolated")), "out {guard}: {out:?}");
            let into = super::steer_enqueue_store(&store, "raw", "note", guard, "a").await;
            assert!(matches!(&into, Err(e) if e.contains("isolated")), "into {guard}: {into:?}");
            let plain = super::steer_enqueue_store(&store, "b", "note", guard, "a").await;
            assert!(plain.is_ok(), "ordinary workers are unchanged, {guard}: {plain:?}");
        }
        assert!(super::isolated_card_note_refusal("raw", "raw", "board-progress").is_none(), "its own card");
    }
}

#[cfg(test)]
pub(super) mod owner_send_staged_tests {
    #[test]
    fn no_board_sends_directly_even_on_a_staging_lane() {
        assert!(super::owner_send_staged(true, false, || true), "a staging lane stages an owner command");
        assert!(!super::owner_send_staged(true, true, || true), "no_board goes straight to the worker");
        assert!(!super::owner_send_staged(false, false, || true), "only owner sends are staged");
        assert!(!super::owner_send_staged(true, false, || false), "a lane that does not stage delivers");
    }
}

/// Text a board write carries to a worker: a note, a review or status request,
/// a callback, an overlap notice.
pub(super) fn is_card_note_guard(guard: &str) -> bool {
    is_board_guard(guard) || guard == "status-request" || guard.starts_with("task-callback:")
}

/// AN ISOLATED WORKER'S CARD NEVER BECOMES A MESSAGE (owner, 2026-12-21:
/// "isolated just means it cant communicate with other workers"). The card and
/// its note are kept; only typing them into another worker is refused. Notes
/// INTO an isolated worker are refused by its isolation gate, which covers
/// every guard. A bilateral pair (CC_PEERS) may already message each other.
pub(crate) fn isolated_card_note_refusal(sender: &str, target: &str, guard: &str) -> Option<&'static str> {
    if sender.is_empty() || sender == target || !is_card_note_guard(guard) || !session_is_isolated(sender)
        || speaks_for_owner(sender) || bilateral_peers(sender, target)
    {
        return None;
    }
    tracing::info!(sender, target_worker = target, guard, verdict = "isolated_card_note_not_sent", measured = true, n_considered = 1,
        "an isolated worker's card note stays on the card; it is not typed into another worker");
    Some("sender is isolated: its note stays on the card and is not typed into another worker")
}

pub(crate) fn board_off_refusal(name: &str, guard: &str) -> Option<&'static str> {
    // Isolation has its own, stricter rules and its own refusal text.
    if !is_board_guard(guard) || session_is_isolated(name) || !crate::api::board_lifecycle::board_unused(name) {
        return None;
    }
    tracing::info!(session = name, guard, verdict = "board_unused_suppressed", measured = true, n_considered = 1,
        "board automation not delivered: every board switch is off for this worker");
    Some("target has every board switch off: board automation is not delivered into it.")
}

pub(crate) fn isolation_refusal(name: &str, origin: SendOrigin) -> Option<&'static str> {
    (origin == SendOrigin::Automation && session_is_isolated(name)).then_some(
        "target is an isolated (raw-agent) worker: amux automation is not delivered into it. \
         The owner's own send still works.",
    )
}

/// The `guard` a send carries when a live selector parks it on the queue.
///
/// Split out so the shipped path and its test share ONE definition. The park
/// passed `""` unconditionally, which is the exact value the queue's isolation
/// gate reads as "the owner", so an automated send that happened to find the
/// lane at a picker was laundered into an owner send (AMUX-3764). An empty
/// guard also drops the per-producer dedupe, which is a defect independent of
/// isolation.
pub(crate) fn park_guard(origin: SendOrigin) -> &'static str {
    match origin {
        SendOrigin::Automation => "deferred-automation",
        SendOrigin::Owner => "",
    }
}

pub(crate) async fn send_text(
    state: &AppState,
    name: &str,
    text: &str,
    defer_if_busy: bool,
    origin: SendOrigin,
) -> (bool, String) {
    let mut queue_id = None;
    send_text_inner(
        state,
        name,
        text,
        SendMode::deferring(defer_if_busy, origin),
        &mut queue_id,
    )
    .await
}

pub(super) async fn send_text_with_queue_id(
    state: &AppState,
    name: &str,
    text: &str,
    defer_if_busy: bool,
    origin: SendOrigin,
) -> ((bool, String), Option<String>) {
    let mut queue_id = None;
    let result = send_text_inner(
        state,
        name,
        text,
        SendMode::deferring(defer_if_busy, origin),
        &mut queue_id,
    )
    .await;
    (result, queue_id)
}

/// WHAT "sent" MEANS, as a pure function of the send's own verdict string.
///
/// `send_post` derived `submitted`/`submission` inline, and the scheduler now
/// needs the identical classification to put on a run row. Two spellings of the
/// same fact drift (D6), and this one decides whether an audit row says a
/// command was delivered — so it is computed in ONE place and both callers read
/// it. Returns `(submitted, submission)`; `None` is the honest third state, not
/// a failure (ethos rule 3).
pub(crate) fn submission_verdict(ok: bool, msg: &str) -> (Option<bool>, &'static str) {
    if ok && msg == "no suggestion found" {
        // An empty composer submit is a probe for a suggested prompt. Finding
        // none means the probe ran and changed nothing; it is not a confirmed
        // message. ATE-75 was the live counterexample: this arm emitted a
        // zero-character `message.sent` event and `submission=confirmed`, then
        // the dashboard silently tried a best-effort Enter fallback.
        (Some(false), "no_effect")
    } else if msg.starts_with("queued")
        || matches!(
            msg,
            "sent (waiting for in-flight boot)" | "sent (auto-woke)"
        )
    {
        (None, "deferred")
    } else if msg.contains("could not be verified") {
        (None, "unverified")
    } else if ok {
        (Some(true), "confirmed")
    } else {
        (Some(false), "not_submitted")
    }
}

/// What an automated delivery actually did.
///
/// Note there is no `ok` field. `ok` is the send path's "did the request do its
/// job" bit, and it is true for a queued message, for an unverified one, and for
/// a message still sitting in the composer — reading it as "delivered" is the
/// exact conflation that put `status:"ok"` on 20k run rows. The caller must
/// decide from `submitted` and `refused`, which cannot be misread that way.
pub(crate) struct AutoDelivery {
    /// The send path's own verdict string, verbatim — it is what a human reads
    /// in the run history and in the run-now toast.
    pub message: String,
    /// `Some(true/false)` once read back from Claude Code's artifacts; `None`
    /// while queued, or when the composer could not be read.
    pub submitted: Option<bool>,
    pub submission: &'static str,
    /// The steering-queue row this message is waiting in, when queued. It is the
    /// only handle anyone has on a message that has not landed yet, so it rides
    /// on the run row rather than being discoverable only by grepping a table.
    pub queue_id: Option<String>,
    /// Terminal refusal: nothing was delivered and nothing is pending. The
    /// caller must record this as a REFUSAL, never as a run that succeeded.
    pub refused: bool,
}

/// THE DELIVERY ENTRY POINT FOR AUTOMATED SENDERS (AMUX-2647) — the scheduler.
///
/// Deliberately NOT `send_text(.., defer_if_busy = true)`, which is the HTTP
/// send's rule: that only defers on a live SELECTOR, so a merely GENERATING lane
/// falls straight through and gets typed into mid-turn. For a human pressing
/// send that is a considered trade; for a scheduled command nobody is watching
/// it is how a fire lands in the middle of someone's turn at 3am.
///
/// So an automated send follows the STEERING rule instead: deliver at a turn
/// boundary, otherwise park on the steering queue and let `steer_deliver_loop`
/// own the wait — including the `AMUX_STEER_MAX_AGE_S` deadline past which the
/// message goes into the running turn anyway. That loop is also the only
/// delivery path with a retry behind it, which is what a fire needs: the
/// scheduler has already advanced `next_run` by the time we get here, so a
/// message dropped on the floor is not fired again.
///
/// Three outcomes and no fourth: delivered (verified), queued (with the row id),
/// or refused (with the reason). `ok == true` never means "delivered" on its
/// own — read `submitted`.
/// A schedule's delivery guard (`sched:<id>`, set by the scheduler).
pub(crate) fn is_schedule_guard(guard: &str) -> bool {
    guard.starts_with("sched:")
}

/// Guards for deliveries that carry the OWNER's own standing configuration
/// rather than amux steering: a schedule (`sched:`) and the goal keeper
/// continuing an owner-set /goal (`goal:`, the owner 2026-09-26: "this needs to
/// have been continued automatically on the harness level. especially since
/// its a /goal"). Both reach isolated workers, as owner input. So does a
/// subscription the owner made, or the worker made for itself (PR #584,
/// `signals::OWN_SEND_GUARD`); a peer's subscription stays automation.
pub(crate) fn is_owner_configured_guard(guard: &str) -> bool {
    is_schedule_guard(guard) || guard.starts_with("goal:") || guard == super::super::signals::OWN_SEND_GUARD
}

pub(crate) async fn deliver_automated(
    state: &AppState,
    name: &str,
    text: &str,
    guard: &str,
) -> AutoDelivery {
    // A schedule into an isolated worker is delivered as owner input; see
    // `is_schedule_guard` and the queue's isolation gate.
    let origin = if is_owner_configured_guard(guard) && session_is_isolated(name) {
        tracing::info!(session = %name, guard, verdict = "isolated_schedule_delivered",
            "owner configuration (schedule or /goal) delivering into an isolated worker");
        SendOrigin::Owner
    } else {
        SendOrigin::Automation
    };
    let refuse = |why: String| AutoDelivery {
        message: why,
        submitted: Some(false),
        submission: "not_submitted",
        queue_id: None,
        refused: true,
    };
    if let Some(why) = board_off_refusal(name, guard) {
        return refuse(why.to_string());
    }
    let classify = |ok: bool, msg: String| {
        let (submitted, submission) = submission_verdict(ok, &msg);
        AutoDelivery {
            message: msg,
            submitted,
            submission,
            queue_id: None,
            refused: !ok,
        }
    };

    // SAME PREDICATE AS THE INVARIANT (AMUX-4784). The conditions and their
    // order are unchanged; what changed is that `schedule_target_refusal` is now
    // the single place they are written, so `schedule.target_can_receive` cannot
    // drift from what actually refuses.
    //
    // A schedule must never be a wake path for an ARCHIVED lane (owner,
    // 2026-08-02). The send path would refuse anyway, but refusing here keeps
    // the reason in the run row instead of surfacing as a nightly `error`
    // forever. Unarchiving is a human's call (ethos rule 8). AMUX-4574 added
    // the paused arm for the same reason: say it in the run row rather than
    // letting auto-wake fail with a 500.
    match schedule_target_refusal(name) {
        Some(TargetRefusal::NoTarget) => return refuse("schedule has no target session".into()),
        Some(TargetRefusal::Unregistered) => {
            return refuse(format!("target '{name}' is not a registered session"))
        }
        Some(TargetRefusal::Archived) => {
            return refuse(format!(
                "target '{name}' is archived — not delivered, not woken"
            ))
        }
        Some(TargetRefusal::Paused) => {
            return refuse(format!(
            "target '{name}' {SCHEDULE_TARGET_PAUSED}; resume it to receive schedules"
        ))
        }
        // ISOLATION IS NOT HOISTED HERE, deliberately. It is refused further
        // down, by `isolation_refusal` on the send path, and moving it would
        // change both the message and the refusal point for a case this card
        // only needed to REPORT on. The invariant still names it, through the
        // same function.
        Some(TargetRefusal::Isolated) | None => {}
    }
    // A blocked session is on a permission/approval dialog. Delivering input
    // could accidentally answer that dialog. The message stays queued (via the
    // steering hold below) and delivers when the block clears.
    if lane_is_blocked(state, name) {
        return refuse(format!(
            "target '{name}' is blocked on a permission dialog — not delivered. \
             Answer the dialog in the terminal; queued messages deliver when it clears."
        ));
    }
    // A stopped (but not archived) lane is `send_text`'s auto-wake path, exactly
    // as under Python. It must NOT be queued: `steer_deliver_loop` skips lanes
    // that are not running and leaves the row pending, so a queued command for a
    // stopped lane would wait forever while the run row claimed it was pending.
    if !is_running(name).await {
        // AUTOMATION by construction: `auto_deliver`'s own doc two lines up
        // says "this is an automated producer, and `guard` already names which
        // one". This branch skipped the queue for a stopped lane, and with it
        // the queue's isolation gate (AMUX-3764).
        let (ok, msg) = send_text(state, name, text, false, origin).await;
        return classify(ok, msg);
    }

    // Age 0: a fire is new, so it is never overdue yet — the deadline belongs to
    // the steering loop, which re-evaluates it every tick with the real age.
    let decision = steer_delivery_for(state, name, 0.0).await;
    if decision == SteerDelivery::AtBoundary {
        // `from_steering = true` makes the callee REFUSE rather than type into a
        // turn that started between the gate and the send. A lost race then
        // falls through to the queue below instead of being reported as failed.
        //
        // NOT `SendMode::drained()` (owner, 2026-09-17: "do it" — closing the
        // scheduler's isolation exemption). `drained()`'s `origin: Owner` is
        // correct for an ACTUAL queue drain (`steer_enqueue`'s isolation gate
        // already ran when the row was enqueued, so re-checking would be
        // redundant) — but THIS branch never touches the queue at all, it is
        // the scheduler's own "try it immediately, we're at a boundary" fast
        // path. Reusing `drained()` here borrowed an "already vetted" origin
        // for text that was never vetted, so a schedule firing on an isolated,
        // running, at-a-boundary lane typed straight into its pane — the one
        // path `isolation_refusal`'s general fix (AMUX-3764/3765) did not
        // reach, because it looked like a queue drain from the inside. Both
        // sibling `SendMode::drained()` call sites (session_verbs.rs's own
        // steering-queue walk, and the idle-report drain) DO iterate real
        // `steering_queue` rows and keep `origin: Owner` correctly.
        let mode = SendMode {
            defer_if_busy: false,
            from_steering: true,
            allow_mid_turn: false,
            hook_confirmed_idle: false,
            origin,
        };
        let mut queue_id = None;
        let (ok, msg) = send_text_inner(state, name, text, mode, &mut queue_id).await;
        if ok {
            return classify(ok, msg);
        }
        tracing::info!(
            session = %name, reason = %msg,
            "automated send lost the boundary race — parking on the steering queue"
        );
    }
    // No sender lane: this is an automated producer, and `guard` already names
    // which one. An empty sender means the stall notice has no lane to tell —
    // which is the truth, rather than a guess that would misattribute it.
    // AF-188: the enqueue can now refuse. The ONLY refusal it makes is a
    // permanently-blocked target, so this is terminal — reporting it as
    // "queued" would be the exact false belief this whole path exists to stop.
    match steer_enqueue(state, name, text, guard, "").await {
        Ok(queue_id) => AutoDelivery {
            message: format!("queued (steering) — delivers to '{name}' at its next turn boundary"),
            submitted: None,
            submission: "deferred",
            queue_id: Some(queue_id),
            refused: false,
        },
        // The REASON the enqueue gave, not a hardcoded one. This branch said
        // `"archived"` unconditionally, so widening the refusal to cover
        // no-env-file would have told a caller who mistyped a lane name that the
        // lane "is archived" — a false statement about a lane that does not
        // exist (amux-frustrations, reviewing AF-188; it was the blocker that
        // made this more than a one-line change).
        Err(reason) => AutoDelivery {
            message: block_reason_refused(reason, name),
            submitted: Some(false),
            submission: "refused",
            queue_id: None,
            refused: true,
        },
    }
}

/// How a send should behave, and on whose authority.
///
/// Grouped when `origin` made this eight positional arguments, four of them
/// bools (AMUX-3764). Four adjacent bare `false`s at a call site is how the
/// wrong flag gets passed, and `allow_mid_turn` in particular decides whether
/// amux types into a RUNNING turn — not a flag to hand to argument order.
pub(crate) struct SendMode {
    pub defer_if_busy: bool,
    pub from_steering: bool,
    /// OVERDUE delivery (AMUX-2642): the message has waited past
    /// `AMUX_STEER_MAX_AGE_S` for a boundary that is not coming, so it goes into
    /// the running turn and Claude Code folds it in at its own boundary. Only
    /// the steering tick sets this, and only after the deadline.
    pub allow_mid_turn: bool,
    /// The caller already knows the session is idle (e.g. the Stop hook just
    /// reported it). Skip the pane-based generating checks — the hook report
    /// IS the authority (D1 exit: reported state outranks the scrape).
    pub hook_confirmed_idle: bool,
    pub origin: SendOrigin,
}

impl SendMode {
    /// The ordinary send: no deferral, not from the queue, never mid-turn.
    pub(super) fn plain(origin: SendOrigin) -> Self {
        Self {
            defer_if_busy: false,
            from_steering: false,
            allow_mid_turn: false,
            hook_confirmed_idle: false,
            origin,
        }
    }
    pub(super) fn deferring(defer_if_busy: bool, origin: SendOrigin) -> Self {
        Self {
            defer_if_busy,
            ..Self::plain(origin)
        }
    }
    /// A drain off the steering queue. The claimed-row delivery boundary
    /// restores its persisted origin before checking the current isolation.
    pub(super) fn drained(allow_mid_turn: bool, hook_confirmed_idle: bool) -> Self {
        Self {
            defer_if_busy: false,
            from_steering: true,
            allow_mid_turn,
            hook_confirmed_idle,
            origin: SendOrigin::Owner,
        }
    }
}

/// One in-flight send per lane.
///
/// EVERY send begins `send_key(name, "C-u")` — it clears the composer before
/// writing its own text. That is right for ONE send and destructive for two:
/// the second send's C-u wipes text the first has typed but whose submit the
/// agent has not consumed yet, and the first message is gone with its
/// `submit_verdict` still reading `confirmed`, because the keystrokes really
/// were delivered.
///
/// Measured on this lane, 2026-09-10 (owner: "i just sent a message to this
/// worker but it disapeared"):
///   11:53:05  DIRECT-SEND  "recreate the board task details page ..."  LOST
///   11:53:10  QUEUE-DRAIN  "figure oput why this keeps appearing ..."  LOST
///   11:54:00  DIRECT-SEND  "i just sent a message ..."                 ARRIVED
/// Those two are the only writes in the hour that landed within 5s of each
/// other, and they are exactly the two that vanished. The direct-send path and
/// the steering drain are separate tasks and nothing serialised them.
///
/// The lock is held across the whole C-u → paste → Enter sequence, so a
/// concurrent send waits rather than cutting into the middle of one.
pub(super) static LANE_SEND_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();

pub(super) fn conversation_restarts() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static ACTIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}
pub(super) struct ConversationRestart(pub(super) String);
impl ConversationRestart {
    pub(super) fn begin(name: &str) -> Self {
        conversation_restarts()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.into());
        Self(name.into())
    }
    pub(super) fn active(name: &str) -> bool {
        conversation_restarts()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(name)
            || meta_i64(&load_meta(name), RECYCLE_IN_PROGRESS_KEY) > 0
    }
    pub(super) fn description(name: &str) -> &'static str {
        let meta = load_meta(name);
        if meta_i64(&meta, RECYCLE_IN_PROGRESS_KEY) > 0
            && !interrupted_recycle_due(&meta, now_i64())
        {
            "conversation recycle held; owner retry required"
        } else {
            "worker restarting"
        }
    }
}
impl Drop for ConversationRestart {
    fn drop(&mut self) {
        conversation_restarts()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

pub(crate) fn lane_send_lock(name: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let map = LANE_SEND_LOCKS.get_or_init(Default::default);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.entry(name.to_string()).or_default().clone()
}

/// Does the composer hold EXACTLY the message steering is delivering right now?
///
/// Then the draft is amux's own earlier paste whose Enter never took (the lane
/// was mid-turn), not a human's unsaved thought. `steering_draft_preserved`
/// used to protect it from its own sender: measured 2026-09-24 on amux-helper,
/// the owner's first queued message sat pasted in the composer from 06:27 and
/// eleven more queued behind it, refused 4x every ~9s, while the lane read
/// idle between turns. The rule applies to every steering delivery. Pure so the
/// exact-match rule is tested.
/// Rounds of C-u + BSpace that clear a multi-line composer.
pub(super) const CLEAR_ROUNDS: usize = 12;

/// Whether the leading Escape has anything to do: a composer that is plainly
/// empty (or shows only its placeholder) has nothing to clear, and an Escape
/// there can only interrupt a turn Claude Code just started (MSG-123492).
pub(crate) fn escape_wanted(frame: &str) -> bool {
    !matches!(composer_state(frame), ComposerState::Empty | ComposerState::Placeholder(_))
}

/// Whether the stuck-composer sweep may resubmit `draft`: only when it is one
/// of amux's recent deliveries to this lane, whole. A delivery is stored as its
/// body; the pane holds the stamp plus the body, so the draft must end with a
/// body of at least 8 characters. A header alone, or a human's draft, is refused.
pub(crate) fn sweep_may_submit(draft: &str, recent_bodies: &[String]) -> bool {
    let d: String = draft.split_whitespace().collect();
    recent_bodies.iter().any(|b| {
        let b: String = b.split_whitespace().collect();
        b.chars().count() >= 8 && (d == b || d.ends_with(&b))
    })
}

/// The bodies amux typed or queued into this lane's pane in the last two
/// hours: deliveries only (`delivery` direct or queued; not chat-tab rows,
/// which never reach the pane), so text from elsewhere is never a match (land
/// review F1). The owner's dashboard sends are deliveries too, so a rewound
/// one is resubmitted like any other.
pub(super) fn recent_delivery_bodies(state: &AppState, name: &str) -> Vec<String> {
    let Ok(conn) = state.store.read() else { return vec![] };
    // cmd_history.ts is milliseconds (invariants TIMESTAMP_COLUMNS).
    let since = (now_i64() - 7200) * 1000;
    let Ok(mut st) = conn.prepare(
        "SELECT text FROM cmd_history WHERE session=?1 AND ts>=?2 AND delivery IN ('direct','queued') AND type<>'chat' ORDER BY id DESC LIMIT 40",
    ) else { return vec![] };
    let out = st
        .query_map(rusqlite::params![name, since], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    out
}

pub(super) fn composer_holds_this_delivery(draft: &str, text: &str) -> bool {
    let want: String = text.split_whitespace().collect();
    want.chars().count() >= 8 && draft == want
}

/// Submit the lane's own pasted steering message at an idle boundary. Returns
/// None when the draft is not this delivery (the human-draft guard applies).
pub(super) async fn submit_own_steering_draft(
    state: &AppState,
    name: &str,
    text: &str,
) -> Option<(bool, String)> {
    let send_lock = session_send_lock(name);
    let _guard = send_lock.lock().await;
    let raw = tmux_capture(name, 25).await;
    let draft = composer_state(&raw).typed()?.to_string();
    if !composer_holds_this_delivery(&draft, text) {
        return None;
    }
    if detect_claude_status(&raw) == "active" || pane_bar_says_generating(&raw) {
        return Some((
            false,
            "this message is already pasted in the composer; the lane is mid-turn, so it is submitted at the next idle boundary".into(),
        ));
    }
    let preview = chars_truncate(&draft, 120);
    tracing::warn!(
        session = %name,
        preview = %preview,
        measured = true,
        n_considered = 1,
        verdict = "steering_own_draft_submitted",
        "the composer draft is this steering delivery's own earlier paste; submitting it instead of preserving it as a human draft"
    );
    emit_event(
        state,
        name,
        "session.own_draft_submitted",
        Some(json!({"preview": preview})),
        None,
        "steering",
    )
    .await;
    let sent_at = now_f64();
    send_key(name, "Enter").await;
    let (submission, retried) =
        verify_submitted(name, text, sent_at, !is_slash_command(text)).await;
    Some(send_outcome(submission, false, retried))
}

/// Is `draft` (a composer `Typed` value: whitespace already stripped) exactly a
/// user turn the lane's own transcript has already recorded?
///
/// `steering_draft_preserved` refuses to touch a composer draft because it
/// might be a human's unsaved thought. That is right for text nobody has seen,
/// and wrong for text the provider has provably already RECEIVED: then the draft
/// is a stale duplicate (Claude Code restoring input after an interrupt, or a
/// re-paste), and preserving it blocks every later delivery forever. Measured
/// 2026-09-24 on the `amux` lane: a draft identical to a user turn recorded at
/// 03:09:00Z held steering for ~11h (4 refusals every ~9s) while the owner's
/// messages went nowhere and the dashboard read "unsubmitted text".
///
/// Exact equality only. A human draft that merely CONTAINS a delivered prefix,
/// or extends one, is not matched and stays preserved.
pub(super) fn draft_matches_delivered_turn(draft: &str, records: &[Value]) -> bool {
    let draft: String = draft.split_whitespace().collect();
    if draft.chars().count() < 8 {
        return false;
    }
    records.iter().any(|r| {
        if r.get("type").and_then(Value::as_str) != Some("user") {
            return false;
        }
        let Some(content) = r.get("message").and_then(|m| m.get("content")) else {
            return false;
        };
        let text: String = match content {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            _ => return false,
        };
        text.split_whitespace().collect::<String>() == draft
    })
}

/// Clear a composer draft that duplicates an already-delivered user turn, so
/// steering can deliver behind it. Returns true only when the draft matched,
/// Ctrl-U was sent, and a fresh capture shows the composer no longer typed.
pub(super) async fn clear_delivered_duplicate_draft(state: &AppState, name: &str) -> bool {
    if !writes_claude_transcript(&provider_of(&parse_env(name))) {
        return false;
    }
    let Some(path) = session_jsonl_path(name) else {
        return false;
    };
    let send_lock = session_send_lock(name);
    let _guard = send_lock.lock().await;
    let raw = tmux_capture(name, 25).await;
    let Some(draft) = composer_state(&raw).typed().map(str::to_string) else {
        return false;
    };
    let records = iter_jsonl_tail(&path, 4 * 1024 * 1024);
    if !draft_matches_delivered_turn(&draft, &records) {
        return false;
    }
    send_key(name, "C-u").await;
    sleep_ms(200).await;
    let cleared = composer_state(&tmux_capture(name, 25).await).typed().is_none();
    let preview = chars_truncate(&draft, 120);
    tracing::warn!(
        session = %name,
        preview = %preview,
        cleared,
        measured = true,
        n_considered = records.len(),
        verdict = "steering_delivered_duplicate_draft_cleared",
        "composer draft duplicated a user turn already in the transcript; cleared it so queued steering can deliver"
    );
    emit_event(
        state,
        name,
        "session.stale_draft_cleared",
        Some(json!({"preview": preview, "cleared": cleared})),
        None,
        "steering",
    )
    .await;
    cleared
}

pub(super) async fn send_text_inner(
    state: &AppState,
    name: &str,
    text: &str,
    mode: SendMode,
    queue_id: &mut Option<String>,
) -> (bool, String) {
    send_text_inner_bound(state, name, text, mode, None, queue_id).await
}

pub(super) async fn send_text_inner_bound(
    state: &AppState,
    name: &str,
    text: &str,
    mode: SendMode,
    delivery: Option<&str>,
    queue_id: &mut Option<String>,
) -> (bool, String) {
    // Profiled (owner, 2026-10-29): GET /api/debug/send-profile and the
    // `send_profile` / `send_slow` log lines say where each send's time went.
    // Boxed: `profiled` moves its future through two task-local scopes, and
    // a debug build copies a by-value send future at each move. Unboxed, a
    // board-drive pickup overflowed the 2 MiB maintenance stack (AF-1014).
    crate::api::send_profile::profiled(name, text.chars().count(),
        Box::pin(LOOK.scope(std::cell::RefCell::new(None),
            Box::pin(send_text_inner_bound_body(state, name, text, mode, delivery, queue_id))))).await
}

pub(super) async fn send_text_inner_bound_body(
    state: &AppState,
    name: &str,
    text: &str,
    mode: SendMode,
    delivery: Option<&str>,
    queue_id: &mut Option<String>,
) -> (bool, String) {
    let cleaned = pane_text(text);
    let text: &str = &cleaned;
    // Serialise per lane. Taken before any pane state is read, because the
    // decisions below (is it generating? is a picker up?) are read-then-act on
    // the same composer this is about to clear.
    let lock = lane_send_lock(name);
    let waited = std::time::Instant::now();
    let _send_guard = lock.lock().await;
    let waited_ms = waited.elapsed().as_millis();
    crate::api::send_profile::mark("lane_lock");
    if waited_ms > 250 {
        // Countable: a sweep can see how often two producers aim at one lane.
        tracing::info!(
            session = %name, waited_ms = waited_ms as i64, verdict = "lane-send-serialised",
            "a concurrent send to this lane waited instead of clearing another send's composer"
        );
    }
    // A process-local lock disappears on exec/SIGKILL. The durable recycle
    // intent keeps direct input and queue drains off the retiring provider
    // until boot recovery has finished launching its replacement.
    if meta_i64(&load_meta(name), RECYCLE_IN_PROGRESS_KEY) > 0 {
        tracing::info!(session = name, delivery_id = delivery,
            measured = true, n_considered = 1, verdict = "conversation_restart_delivery_held",
            "the unfinished conversation recycle retains input for its replacement");
        return (false, "worker is still starting (conversation recycle pending)".into());
    }
    let SendMode {
        defer_if_busy,
        from_steering,
        allow_mid_turn,
        hook_confirmed_idle,
        origin,
    } = mode;
    // ZERO AMUX HARNESS INTO AN ISOLATED LANE, AT THE LAYER THAT ACTUALLY TYPES
    // (AMUX-3764). The gate on `steer_enqueue` is correct and complete for the
    // QUEUE, and three producers never touch the queue: `deliver_hot_config`
    // types a slash command straight in, and the two channel notices in
    // `channels.rs` call `send_text` directly. Gating those three by name would
    // rebuild the consumer list bc6d3067 was written to delete, so the check
    // goes where every path to a pane converges.
    //
    // It also closes a hole the queue gate could not see: the `defer_if_busy`
    // park below re-enqueued with an EMPTY guard, so an automated send that
    // happened to find the lane at a selector was laundered into an owner send.
    if let Some(refusal) = isolation_refusal(name, origin) {
        return (false, refusal.into());
    }
    // Only an admitted input may mark an Amux delivery. A refused automated
    // nudge must not stamp the raw owner's next prompt as harness input.
    super::super::pane_prompts::note_delivery(name, text);
    if origin == SendOrigin::Owner && is_limit_lift_command(text) {
        note_limit_lift(name, "owner_command");
    }
    // AMUX-4574: same rule at the layer that types, before the herdr branch
    // returns past every other check.
    if (origin == SendOrigin::Automation || from_steering) && lane_is_paused(name) {
        return (
            false,
            "target is paused: amux automation is not delivered into a paused worker. \
                        The owner's own send still works."
                .into(),
        );
    }
    let cfg = parse_env(name);
    let pane = iterm2_id(&cfg);
    if !pane.is_empty() {
        let (ok, detail) = super::super::iterm2::send(&pane, &pane_text(text), true).await;
        tracing::info!(session = name, ok, %detail, measured = true, n_considered = 1,
            verdict = if ok { "iterm2_sent" } else { "iterm2_send_failed" }, "message typed into an attached iTerm2 pane");
        return (ok, detail);
    }
    // ACW-6: every producer (owner send, peers, steering, schedules, board
    // dispatch) has converged by here, after the isolation and pause
    // gates. The worker type's adapter delivers, or the terminal
    // pipeline below does.
    let adapter = crate::api::worker_exec::adapter_for(
        &crate::api::worker_exec::worker_type_of_env(cfg.get("CC_WORKER_TYPE")),
    );
    let adapter_input = if adapter.worker_type() != amux_core::worker_type::WorkerTypeId::CODING
        || backend_of_cfg(&cfg) == "herdr"
    {
        super::super::owner_direction::reminder(state, name, text, origin, delivery).await
            .map(|note| format!("{note}{text}"))
    } else { None };
    let text = adapter_input.as_deref().unwrap_or(text);
    if let crate::api::worker_exec::Dispatch::Handled(r) =
        adapter.deliver(state, name, text, origin).await
    {
        crate::api::worker_exec::note_dispatch(name, "deliver", adapter.worker_type());
        return r;
    }
    if backend_of_cfg(&cfg) == "herdr" {
        return herdr_send(name, text).await;
    }
    // What the worker last reported about its turn. The lookup makes tmux calls of its own
    // (0.3 s), so it runs beside the checks below and is read where it is needed.
    let mut reported_turn = (!from_steering && !hook_confirmed_idle && !text.is_empty()).then(|| {
        let (st, n) = (state.clone(), name.to_string());
        tokio::spawn(async move { boundary_signals(&st, Some(&n)).await.and_then(|s| s.turn_boundary_status(&n)) })
    });
    let boot_meta = load_meta(name);
    let boot_pending = boot_meta
        .get("boot_readiness_pending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let legacy_boot = now_i64() - meta_i64(&boot_meta, "last_started") < 20
        && !boot_meta.contains_key("boot_readiness_pending");
    let mut out_st = tmux_capture(name, 15).await;
    let starting = boot_meta
        .get("boot_start_scheduled")
        .and_then(Value::as_bool)
        == Some(true)
        || session_op_lock(name).try_lock().is_err();
    let boot_in_flight = boot_delivery_held(
        &out_st,
        &meta_str(&boot_meta, "boot_previous_frame"),
        boot_pending,
        boot_meta.get("boot_fresh_launch").and_then(Value::as_bool) == Some(true),
        starting,
        legacy_boot,
    );
    if boot_in_flight {
        let visible_ui = !out_st.is_empty() && agent_ui_visible(&strip_ansi(&out_st));
        if from_steering && boot_pending && visible_ui && !starting && !legacy_boot {
            tracing::warn!(
                session = %name,
                measured = true,
                n_considered = 1,
                verdict = "boot_pending_cleared_for_visible_provider_ui",
                "boot readiness was still pending, but the provider UI is visible; falling through to normal picker/draft delivery gates instead of masking the live state"
            );
            update_meta(name, &[("boot_readiness_pending", json!(false))]);
        } else if from_steering {
            return (
                false,
                "boot readiness not freshly observed; durable message remains queued".into(),
            );
        } else {
            return queue_boot_prompt_with_id(state, name, text, origin, queue_id).await;
        }
    } else if boot_pending {
        update_meta(name, &[("boot_readiness_pending", json!(false))]);
    }
    if from_steering && composer_state(&out_st).typed().is_some() {
        if let Some(submitted) = submit_own_steering_draft(state, name, text).await {
            return submitted;
        }
        if clear_delivered_duplicate_draft(state, name).await {
            out_st = tmux_capture(name, 15).await;
        }
    }
    if from_steering && composer_state(&out_st).typed().is_some() {
        tracing::warn!(
            session = name,
            measured = true,
            n_considered = 1,
            verdict = "steering_draft_preserved",
            "existing composer draft retained; no repaste or clear"
        );
        return (
            false,
            "composer contains a draft; durable message remains queued".into(),
        );
    }
    if !out_st.is_empty() && at_resume_picker(&strip_ansi(&out_st)) {
        return (false, "session is in resume picker".into());
    }
    // The background-conversation manager (opened with `←`) draws its OWN
    // composer over the lane, and it starts a NEW task rather than messaging
    // this session — so typing here silently addresses the wrong thing.
    //
    // COLLAPSE, VERIFY, THEN DELIVER (AMUX-2681). The original guard refused
    // and named the key. That is safe but UNACTIONABLE: the only actor who can
    // press esc is a human at the pane, and the entire point of a lane is that
    // nobody is at the pane. Measured cost of the pure refusal, from
    // `_amux_request_log`: the `amux` lane sat unreachable for 5.04h across 12
    // sends from 3 distinct clients (2026-08-10 06:35:49 -> 11:37:58) with
    // steering queued behind it and 22 todo cards untouched.
    //
    // ESCAPE IS THE ONLY KEY PRESSED. The footer also offers `enter` (opens the
    // SELECTED row — a DIFFERENT conversation if the cursor has moved) and
    // `ctrl+x` (deletes all). Escape returns to this conversation, and on an
    // idle lane with an empty composer it is a no-op. That no-op is what makes
    // it safe when the DETECTOR is wrong, which it demonstrably is: AMUX-2680
    // had the headline matching a lane's own prose for 6.6h, and tmux rewrap
    // can still land that phrase at a line start.
    //
    // ...but the no-op holds ONLY while the lane is idle. Escape mid-turn
    // INTERRUPTS Claude Code, so pressing it on a false positive would upgrade
    // "unreachable" to "work destroyed" — the detector paying its cost in the
    // same resource as the fault (ethos rule 7). So the keypress is gated on
    // the frame NOT reading active, and a generating lane is refused instead.
    //
    // THE VERDICT IS A POSITIVE RE-READ, NEVER A TIMER: after the keypress we
    // re-capture and require `composer_state` to have LEFT BackgroundManager.
    // If it has not, we refuse exactly as before — so this can only ever add a
    // delivery that used to fail, never lose one that used to work.
    if !out_st.is_empty() && composer_state(&out_st) == ComposerState::BackgroundManager {
        let generating = detect_claude_status(&out_st) == "active";
        let mut collapsed = false;
        if bg_view_collapse_enabled() && !generating {
            send_key(name, "Escape").await;
            sleep_ms(400).await;
            let re = tmux_capture(name, 15).await;
            if !re.is_empty() && composer_state(&re) != ComposerState::BackgroundManager {
                collapsed = true;
                out_st = re;
            }
        }
        if !collapsed {
            return (false, bg_view_refusal(generating));
        }
    }
    let mut needs_wake = false;
    let mut tmux_unanswered = false;
    if !out_st.is_empty() && at_shell_prompt(&strip_ansi(&out_st)) {
        needs_wake = true; // terminal visible but Claude has exited
    } else {
        match running_measured(name).await {
            Some(true) => {}
            Some(false) => needs_wake = true,
            None => tmux_unanswered = true,
        }
    }
    if tmux_unanswered && !from_steering {
        // The worker may be alive, so it is not started. The durable row reaches
        // it at its next boundary, once tmux answers.
        tracing::warn!(session = name, measured = false, n_considered = 1,
            verdict = "send_held_tmux_unanswered",
            "tmux did not answer, so the send queued instead of starting the worker");
        let (ok, msg) = queue_boot_prompt_with_id(state, name, text, origin, queue_id).await;
        return if ok && !text.trim().is_empty() {
            (true, "queued (steering) — tmux did not answer, worker left as it is".into())
        } else {
            (ok, msg)
        };
    }
    if needs_wake || tmux_unanswered {
        if from_steering {
            return (
                false,
                "worker is not ready; durable message remains queued".into(),
            );
        }
        if !env_path(name).exists() {
            return (false, "not running".into());
        }
        // Persist before boot; failure/restart cannot lose the accepted bytes.
        let queued = queue_boot_prompt_with_id(state, name, text, origin, queue_id).await;
        if !queued.0 {
            return queued;
        }
        let (ok, error) = start_session_as("send-boot", state, name, "", false).await;
        if !ok {
            tracing::warn!(session=name,%error,measured=true,n_considered=1,verdict="boot_delivery_start_failed","start failed; accepted prompt remains queued for explicit recovery");
        }
        let lost = meta_str(&load_meta(name), "start_conversation_lost");
        if ok && !lost.is_empty() {
            return (
                queued.0,
                format!("{}; the worker was stopped and started a NEW conversation ({lost}), so it has lost its earlier context", queued.1),
            );
        }
        return queued;
    }
    let mut text = text.to_string();
    if text.is_empty() {
        // Suggested-prompt extraction (py:25501): pull the ❯ suggestion.
        let pane = tmux_capture(name, 0).await;
        let clean = strip_ansi(&pane);
        // A SELECTOR IS NOT A SUGGESTION. ACCEPT THE HIGHLIGHTED OPTION WITH AN
        // ENTER KEYPRESS (AMUX-3054, generalising AMUX-2952). An empty send is
        // the user pressing "Enter" at the picker. Whatever the picker's shape,
        // numbered ("❯ 1. Submit answers"), a bare label ("❯ Yes"), or a
        // footered list, the correct action is the Enter KEY, which accepts the
        // highlighted default. Extracting the ❯ line and DELIVERING IT AS TEXT
        // re-types the label into a UI that reads KEY events, and since
        // AMUX-2909 pastes picker-shaped panes the label lands as one
        // bracketed-paste event that the picker swallows whole, so the Enter
        // never lands, silently, while the response still says "sent". AMUX-2952
        // pressed Enter for NUMBERED options only; a non-numbered highlighted
        // option still slipped through to the paste path, and a footered picker
        // returned "no suggestion found" so a composer empty-send with no client
        // fallback did nothing. Gate on the SELECTOR STATE, not on the option's
        // numbering, so every picker shape is covered by one rule.
        //
        // A rate-limit menu is ALSO a "waiting" selector, but it has its own
        // handler below that STAMPS `rate_limited_since` before pressing Enter
        // (AMUX-2820). Returning here would drop that stamp, so it is excluded
        // and falls through to the dedicated path.
        if detect_claude_status(&pane) == "waiting" && !is_rate_limit_menu(&pane) {
            let (ok, msg) = send_keys_op(name, "Enter").await;
            // WARN, not info: an empty send landing on a selector is exactly the
            // AMUX-3054 report, and this line is the countable signal a log sweep
            // reads to see the class recur (the two-fix rule). `ok=false` here is
            // a genuine keystroke-delivery failure worth paging on.
            tracing::warn!(
                session = %name, ok, detail = %msg,
                "[picker-enter/AMUX-3054] empty send at a selector: pressed Enter to accept the \
                 highlighted option instead of pasting a label; keys must reach a picker as a KEYPRESS"
            );
            return (
                ok,
                if ok {
                    "pressed Enter on the picker (accepted the highlighted option)".into()
                } else {
                    format!("picker Enter failed: {msg}")
                },
            );
        }
        // ENTER MEANS "SUBMIT WHAT IS IN THE BOX", AND THE BOX HAS TWO SHAPES
        // (The owner 2026-09-24: "pressing enter should send this", a dim
        // "\u{276f} do G4GM-49 and the idle capacity stuff" sitting unsent).
        // Read the RAW frame, because stripping ANSI makes a dim suggestion and
        // real typed text the same string (a_dim_suggestion_is_not_pending_input).
        //  - Typed: real input is already in the composer. Press Enter. Pasting
        //    the extracted line again would double it.
        //  - Placeholder: Claude's dim suggestion. A bare Enter does NOTHING to
        //    it, so fall through and submit the suggestion as text.
        match empty_send_plan(&pane) {
            EmptySendPlan::PressEnter => {
                // ENTER MUST NOT RESUBMIT A MESSAGE THAT WAS ALREADY DELIVERED.
                // 2026-10-24 18:30:22: an empty send from the desktop app found
                // the owner's 18:27 message (delivered, and being worked on) read
                // as typed in amux-cloud's input box, pressed Enter, and the lane
                // received it a second time mid-turn. The owner: "not sure why that
                // was retried thats a bug". Whatever put the text there (Claude
                // Code restoring it, or the transcript's echo read as the
                // composer), Enter on it can only produce a duplicate.
                let typed = match composer_state(&pane) {
                    ComposerState::Typed(t) => t,
                    _ => String::new(),
                };
                let (sess, since) = (name.to_string(), now_i64() * 1000 - EMPTY_SEND_RESUBMIT_WINDOW_MS);
                let rows: Vec<(String, i64)> = state
                    .store
                    .read_async(move |conn| {
                        let mut st = conn.prepare(
                            "SELECT text, ts FROM cmd_history WHERE session=?1 AND ts > ?2 ORDER BY ts DESC LIMIT 20",
                        )?;
                        let rows = st.query_map(rusqlite::params![sess, since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
                        Ok(rows.filter_map(Result::ok).collect())
                    })
                    .await
                    .unwrap_or_default();
                let recent: Vec<String> = rows.iter().map(|(t, _)| t.clone()).collect();
                // The transcript decides whether the matched message arrived:
                // None when there is no readable transcript, which keeps the
                // refusal (a duplicate is the harm this guard exists for).
                let arrived = delivered_message_matching(&typed, &recent).map(|i| {
                    let (text, ts) = &rows[i];
                    session_jsonl_path(name).map(|_| jsonl_submission_since(name, text, (*ts as f64) / 1000.0 - 5.0))
                });
                if let Some(Some(false)) = arrived {
                    tracing::warn!(
                        session = %name, measured = true, n_considered = recent.len(),
                        verdict = "empty_send_recorded_but_not_received",
                        "empty send: the input box holds a message amux recorded as sent, but the worker's \
                         transcript never received it; pressing Enter to deliver it (AF-1834)"
                    );
                }
                if arrived.is_some_and(refuse_resubmit) {
                    tracing::warn!(
                        session = %name, measured = true, n_considered = recent.len(),
                        verdict = "empty_send_resubmit_refused",
                        "empty send: the input box shows a message this worker already received; \
                         did not press Enter, which would deliver it twice"
                    );
                    return (
                        false,
                        "the input box shows a message this worker already received; not sending it again".into(),
                    );
                }
                let (ok, msg) = send_keys_op(name, "Enter").await;
                tracing::info!(
                    session = %name, ok, detail = %msg,
                    measured = true, n_considered = 1,
                    verdict = "empty_send_submitted_typed_composer",
                    "empty send: composer already holds typed input; pressed Enter instead of re-pasting it"
                );
                return (
                    ok,
                    if ok {
                        "pressed Enter to submit the text already in the input box".into()
                    } else {
                        format!("Enter failed: {msg}")
                    },
                );
            }
            EmptySendPlan::Refuse(why) => return (false, why.into()),
            EmptySendPlan::Nothing => {
                tracing::info!(
                    session = %name, measured = true, n_considered = 1,
                    verdict = "empty_send_nothing_to_submit",
                    "empty send: the composer is empty; nothing submitted"
                );
                return (true, "no suggestion found".into());
            }
            EmptySendPlan::ExtractSuggestion => {}
        }
        let nonblank: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
        let footer: Vec<&str> = nonblank[nonblank.len().saturating_sub(4)..]
            .iter()
            .filter(|l| !l.trim_start().starts_with('\u{276f}'))
            .copied()
            .collect();
        if footer.iter().any(|l| {
            let ll = l.to_lowercase();
            ll.contains("to navigate") || ll.contains("enter to select")
        }) {
            return (true, "no suggestion found".into());
        }
        // THE COMPOSER LINE ONLY: the last prompt-glyph line, the same one
        // composer_state classified. Walking further up reads submitted turns,
        // which Claude Code also draws behind a glyph.
        let composer_line = clean
            .lines()
            .rev()
            .find(|l| matches!(l.trim().chars().next(), Some('\u{276f}') | Some('\u{203a}') | Some('>')));
        for line in composer_line.into_iter() {
            let line = line.trim();
            if line.starts_with('\u{276f}') || line.starts_with('\u{203a}') || line.starts_with('>') {
                let suggested = line
                    .trim_start_matches(['\u{276f}', '\u{203a}', '>', '\u{a0}', ' '])
                    .trim();
                if is_provider_composer_hint(suggested) {
                    // The provider's own hint sits on the ❯ line when messages
                    // are queued. Submitting it typed "Press up to edit queued
                    // messages" into amux-helper as an owner message
                    // (2026-10-01 17:18, history row 72415).
                    tracing::info!(
                        session = %name, measured = true, n_considered = 1,
                        verdict = "empty_send_ignored_provider_hint",
                        "empty send: the composer shows the provider's hint, not a suggestion; nothing submitted"
                    );
                    return (true, "no suggestion found".into());
                }
                if !suggested.is_empty() {
                    // A NUMBERED OPTION IS A PICKER, NOT A SUGGESTION
                    // (AMUX-2952, the owner live: "i keep sending enter when it
                    // needs input and its not doing anything").
                    //
                    // At an AskUserQuestion selector the ❯ line reads
                    // "❯ 1. Submit answers". Extracting that as a suggestion
                    // and DELIVERING IT AS TEXT re-types the label into a UI
                    // that reads KEY EVENTS — and since AMUX-2909 routes
                    // picker-shaped panes to bracketed PASTE, the whole string
                    // is swallowed in one piece. Nothing happens, silently,
                    // every time. The footer guard above ("enter to select")
                    // does not save us: AskUserQuestion's review screen has no
                    // such footer.
                    //
                    // What accepting a highlighted option actually takes is the
                    // Enter KEY. Scoped to options that start "N." so a plain
                    // suggested prompt ("❯ retry the failing test") still goes
                    // through the text path unchanged.
                    //
                    // AMUX-3054 note: the SELECTOR-STATE check above now catches
                    // every picker `detect_claude_status` recognises as
                    // "waiting", numbered or not, so reaching HERE means a
                    // numbered picker that detection did NOT classify as waiting.
                    // That is a `detect_claude_status` gap, so this fallback logs
                    // WARN. A nonzero count is the tell that the detector needs
                    // the shape added, and it stops the label ever being pasted.
                    let is_numbered = suggested.split_once('.').is_some_and(|(n, _)| {
                        !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
                    });
                    if is_numbered {
                        let (ok, msg) = send_keys_op(name, "Enter").await;
                        tracing::warn!(
                            session = %name, ok, detail = %msg,
                            "[picker-enter/AMUX-2952] empty send at a numbered selector detect_claude_status \
                             missed: pressed Enter instead of pasting the label (detection gap)"
                        );
                        return (
                            ok,
                            if ok {
                                format!("pressed Enter on the picker (highlighted: {suggested})")
                            } else {
                                format!("picker Enter failed: {msg}")
                            },
                        );
                    }
                    text = suggested.to_string();
                    tracing::info!(
                        session = %name, chars = text.chars().count(),
                        measured = true, n_considered = 1,
                        verdict = "empty_send_submitted_suggestion",
                        "empty send: submitting the composer's suggested prompt as text"
                    );
                    break;
                }
            }
        }
        if text.is_empty() {
            return (true, "no suggestion found".into());
        }
    }
    let structured_status = if from_steering && !hook_confirmed_idle {
        let status = boundary_signals(state, Some(name))
            .await
            .and_then(|signals| signals.turn_boundary_status(name));
        if status.is_none() || (!allow_mid_turn && status.as_deref() != Some("idle")) {
            return (
                false,
                "structured worker state changed or is unmeasured — retry at next turn boundary"
                    .into(),
            );
        }
        status
    } else {
        None
    };
    let (mut generating, mut waiting) = if hook_confirmed_idle {
        (false, false)
    } else if let Some(status) = structured_status.as_deref() {
        (status == "active", status == "waiting")
    } else {
        let status = detect_claude_status(&tmux_capture(name, 12).await);
        (status == "active", status == "waiting")
    };
    // A RATE-LIMIT MENU IS NOT A QUESTION FOR THE USER — answer it and carry on
    // (AMUX-2820). Without this the lane deadlocks: the send parks on the
    // selector, nothing else dismisses a menu, and every later send queues
    // behind the same one. Live specimen: mvs-infra held two messages for 400s+
    // and pressing Enter in the dashboard only added a third.
    if waiting && !session_is_isolated(name) {
        let pane = tmux_capture_live_frame(name).await;
        // The resume-mode selector is amux's to answer, same as the rate-limit
        // menu below (D2; policy set once by the owner 2026-08-19). Answering here
        // unblocks THIS send instead of parking it behind a selector the sweep
        // would only clear on its next pass.
        if resume_mode_action() != "off" && is_resume_mode_prompt(&pane) {
            let (key, choice) = resume_mode_answer(name);
            let (ok, msg) = send_keys_op(name, key).await;
            tracing::warn!(
                session = %name, ok, choice, detail = %msg,
                "answered the resume-mode selector — amux owns this prompt (D2)"
            );
            emit_event(
                state,
                name,
                "session.resume_mode_answered",
                Some(json!({"choice": choice, "ok": ok, "detail": msg})),
                None,
                "status",
            )
            .await;
            if ok {
                waiting = false;
            }
        }
        // The account-switch dialog (D2, AF-1747): after a login rotation the
        // lane's next prompt is held behind it, default highlight Exit.
        if answer_account_switch_prompt(Some(state), name, &pane, "send").await == Some(true) {
            waiting = false;
        }
        if rate_limit_action() != "off" && is_rate_limit_menu(&pane) {
            // STAMP IT BEFORE ANSWERING, so the condition is visible even if the
            // keypress fails — and so a lane whose policy is `off` still shows
            // up as limited rather than merely stuck. /api/sessions reads these
            // keys for credit_limited (AMUX-2820); without the stamp the whole
            // fleet reports healthy while a lane is parked.
            update_meta(
                name,
                &[
                    ("rate_limited_since", json!(now_i64())),
                    (
                        "rate_limited_model",
                        json!(parse_env(name).get_or("CC_MODEL", "")),
                    ),
                ],
            );
            // Enter selects the highlighted default, option 1 "stop and wait".
            // NOT 2 or 3 — those spend money, and choosing to spend is a human's
            // call however cheap it looks from here (ethos rule 8).
            let (ok, msg) = send_keys_op(name, "Enter").await;
            tracing::warn!(
                session = %name, ok, detail = %msg,
                "answered the rate-limit menu with 'stop and wait' — amux owns this prompt (D2)"
            );
            emit_event(
                state,
                name,
                "session.rate_limit_answered",
                Some(json!({"choice": "stop-and-wait", "ok": ok, "detail": msg})),
                None,
                "rate-limit",
            )
            .await;
            if ok {
                // The menu is gone, but the lane is blocked until the limit resets.
                // Do NOT clear the stamp here: the rate_limit_sweep clears it when
                // the lane RESUMES generating (its own activity), so the status
                // persists for the blocked window without any banner-word scrape.
                // Only unblock this send.
                waiting = false;
            }
        }
    }
    if defer_if_busy && waiting {
        // A live selector parks an automated send (py:25545; the
        // AskUserQuestion kill of 2026-07-15).
        //
        // THE GUARD IS NAMED, not erased (AMUX-3764). This passed `""`, which
        // is precisely the value the queue's isolation gate reads as "the
        // owner" — so an automated send that happened to find the lane at a
        // selector was LAUNDERED into an owner send on its way to the queue.
        // The gate above already refuses Automation into an isolated lane, so
        // this is belt-and-braces there; it matters independently because an
        // empty guard also drops the per-producer dedupe the guard provides.
        return match steer_enqueue(state, name, &text, park_guard(origin), &current_peer_sender()).await {
            Ok(id) => {
                *queue_id = Some(id);
                (
                    true,
                    "queued (steering) — session at a selector, delivers when it resolves".into(),
                )
            }
            Err(reason) => (false, block_reason_refused(reason, name)),
        };
    }
    // AN OWNER MESSAGE IS NOT A MENU ANSWER just because a menu is up
    // (2026-09-24, live on ah-toggle-e2e MSG-68664). Owner sends skip the park
    // above so a person can answer a dialog from the dashboard, and that stays
    // true for text that answers the visible options ("1", "yes"). Anything
    // else was typed INTO the permission dialog: the dialog ignored the text,
    // the Enter chose the highlighted "1. Yes", a git commit was approved that
    // nobody approved, and the send still reported `confirmed`. Queue it and
    // say so; steering delivers it once the dialog resolves.
    if waiting && !defer_if_busy && !from_steering {
        let pane = tmux_capture_live_frame(name).await;
        // The owner highlighted AskUserQuestion's "Type something." row and
        // sent their answer: type it INTO the row, then Enter. Same pane lock
        // as the normal path so no other Enter lands mid-answer.
        if fits_free_text_answer(&text) && free_text_answer_slot_highlighted(&pane) {
            let send_lock = session_send_lock(name);
            let _send_guard = send_lock.lock().await;
            if let Err(why) = send_literal(name, text.trim()).await {
                tracing::warn!(session = %name, error = %why, measured = true, n_considered = 1,
                    verdict = "free_text_answer_type_failed",
                    "could not type the owner's answer into the question's free-text row");
                return (false, format!("could not type the answer into the question: {why}"));
            }
            sleep_ms(150).await;
            send_key(name, "Enter").await;
            tracing::info!(session = %name, chars = text.trim().chars().count(), measured = true,
                n_considered = 1, verdict = "free_text_answer_typed",
                "typed the owner's answer into the question's free-text row and pressed Enter; effect unverified");
            return (true, "typed into the question's free-text answer and pressed Enter".into());
        }
        if owner_text_parks_at_dialog(&text, &pane) {
            tracing::warn!(
                session = %name,
                preview = %chars_truncate(&text, 80),
                verdict = "owner_send_parked_at_selector",
                "owner message is not an answer to the visible dialog; queued instead of typed into it"
            );
            return match steer_enqueue(state, name, &text, park_guard(origin), &current_peer_sender()).await {
                Ok(id) => {
                    *queue_id = Some(id);
                    (
                        true,
                        "queued (steering) — worker is waiting on a dialog; delivers once it is answered"
                            .into(),
                    )
                }
                Err(reason) => (false, block_reason_refused(reason, name)),
            };
        }
    }
    if waiting && from_steering {
        // A live selector is NOT overridden by the deadline: typing here and
        // the picker-closing Escape would REJECT the pending tool, which is a
        // destructive answer to a question the user has not answered
        // (AskUserQuestion kill, 2026-07-15). Overdue or not, it waits.
        return (
            false,
            "session at a selector — retry at next idle boundary".into(),
        );
    }
    // PICKER-SHAPED TEXT IS NOT SPECIAL ANY MORE — it just has to be PASTED.
    //
    // py:25676 parks @/slash text whenever the lane is generating, because
    // TYPING it opens Claude Code's autocomplete, the picker eats the Enter and
    // the message sits unsubmitted (the "15:06 @image ghost", 2026-07-10), and
    // the picker-closing Escape would interrupt the turn. That is all true of
    // keystrokes. Measured on a live pane 2026-08-09: typed mid-turn,
    // `@/Users/…/README.md` was lost 1/1 — the composer held it and the turn
    // ended without it. The SAME text delivered mid-turn via
    // `load-buffer` + `paste-buffer -p` was accepted 4/4, each one recorded by
    // Claude Code as a `queue-operation: enqueue` and folded into the turn.
    //
    // A bracketed paste is not a keystroke sequence, so the autocomplete never
    // opens and there is no picker to fight. So the fix is not a better guard
    // around the picker, it is not opening it: picker-shaped text takes the
    // paste path regardless of length. This is what makes the overdue delivery
    // below safe for the three of amux's five queued messages that carry an
    // `@`, which under the old branch could never be delivered to a busy lane
    // at all.
    //
    // `use_paste` is computed BELOW, after the generating re-check, because
    // being mid-turn is itself a reason to paste (AMUX-2909).
    //
    // A USAGE-LIMIT WAIT TAKES NO KEYSTROKES (mxp-gs12 review, 2026-10-18).
    // Checked here, after the rate-limit menu above has been answered and
    // before the idle branch's leading Escape, which is the auto-continue
    // banner's cancel key. See `rate_limit_delivery_hold`.
    if let Some(hold) = rate_limit_hold_for(name, &tmux_capture_live_frame(name).await) {
        // The OWNER's direct send is always delivered. It was only slash
        // commands (`/login`, `/extra-usage`, `/model`) until the owner's
        // "continue" to mixpeek-frustrations sat queued five days out, behind
        // a weekly limit, with the dashboard showing nothing happening
        // (2026-10-20: "sending continue to mixpeek-frustrations doesnt work
        // or do anuthing"; "we should have messages sent to the worker").
        // Typing may cancel Claude's auto-continue, which is the owner's call
        // to make. Schedules, peers and the steering drain are still held.
        if owner_passes_rate_limit_hold(origin, from_steering) {
            let verdict = if text.trim_start().starts_with('/') {
                "rate_limit_hold_owner_command_passed"
            } else {
                "rate_limit_hold_owner_message_passed"
            };
            tracing::warn!(session = %name, source = hold.source(), reset_at = hold.reset_at(),
                measured = true, n_considered = 1, verdict = verdict,
                "owner input typed into a usage-limit wait; it may cancel Claude's auto-continue");
        } else {
            let message = rate_limit_hold_message(hold);
            if from_steering {
                // The drain retries every pass; its skip record and the stall
                // reporter (cond=rate-limited) carry this, so no line per pass.
                tracing::debug!(session = %name, source = hold.source(), verdict = RATE_LIMIT_HOLD_VERDICT,
                    "steering delivery held for a usage-limit wait");
                return (false, format!("{message} (durable message remains queued)"));
            }
            tracing::warn!(session = %name, source = hold.source(), reset_at = hold.reset_at(),
                origin = ?origin, preview = %chars_truncate(&text, 80), measured = true, n_considered = 1,
                verdict = RATE_LIMIT_HOLD_VERDICT,
                "direct send held: the worker is waiting out a usage limit; parked on the steering queue");
            return match steer_enqueue(state, name, &text, park_guard(origin), &current_peer_sender()).await {
                Ok(id) => {
                    *queue_id = Some(id);
                    (true, format!("queued — {message}"))
                }
                Err(reason) => (false, block_reason_refused(reason, name)),
            };
        }
    }
    let mut esc_at: Option<std::time::Instant> = None;
    // Exclusive use of the pane for the whole type+Enter+verify choreography.
    // Without it a second send (or the ghost-rescue sweep) can fire an Enter
    // between our `send-keys -l` and our own Enter, submitting a half-typed
    // message. Taken here, AFTER every early return above, so a refusal never
    // holds the lock.
    let send_lock = session_send_lock(name);
    let _send_guard = send_lock.lock().await;
    // `sent_at` bounds the JSONL evidence window: an OLDER identical message
    // (a second "continue" minutes later) must not count as this send.
    let sent_at = now_f64();
    // A Stop hook authorizes draining the queue, not pressing Escape forever.
    // Another turn/tool can start between that hook and this send lock. Preserve
    // hook-based admission (background agents must not strand the queue), but
    // use the live footer to choose non-interrupting paste and verification.
    // The Sonnet pair lifecycle reproduced rejected tool calls on callbacks
    // whose hook still said idle while the footer said "esc to interrupt".
    if hook_confirmed_idle {
        let live = tmux_capture_live_frame(name).await;
        if idle_hook_frame(&live) == IdleHookFrame::Selector {
            tracing::warn!(session = %name, verdict = "idle_hook_live_selector_wait",
                "idle hook became stale before a live selector — preserving the pending question");
            return (
                false,
                "session at a selector — retry at next idle boundary".into(),
            );
        }
        if idle_hook_frame(&live) == IdleHookFrame::Active {
            generating = true;
            tracing::warn!(
                session = %name, verdict = "idle_hook_live_activity_paste", from_steering,
                "idle hook disagrees with live activity — delivering without Escape"
            );
        }
    }
    if !generating {
        // Fresh re-check right before the Escape (py:25597): "esc to interrupt"
        // in the STATUS BAR is the reliable generating signal. Scoped to the
        // bar, never the transcript — see `pane_bar_says_generating` for the
        // four-hour queue freeze the unscoped substring match caused.
        //
        // Skipped when hook_confirmed_idle: the hook report IS the authority
        // (D1 exit). Re-scraping the pane here overrode the hook for sessions
        // idle with background agents ("esc to interrupt" on the bar from
        // agents, not from generation), freezing the steering queue for 2h+.
        let still_generating = if structured_status.is_some() {
            !steer_lane_at_boundary(state, name).await
        } else if hook_confirmed_idle {
            false
        } else if pane_bar_says_generating(&tmux_capture(name, 12).await) {
            true
        } else {
            // The pane is one witness; the lane's own lifecycle report is the
            // other (D1). A report of a running turn keeps the Escape out of it.
            let reported = match reported_turn.take() {
                Some(asked) => asked.await.ok().flatten(),
                None => boundary_signals(state, Some(name)).await.and_then(|signals| signals.turn_boundary_status(name)),
            };
            let mid_turn = reported.as_deref() == Some("active");
            if mid_turn {
                tracing::warn!(session = %name, from_steering, measured = true, n_considered = 1,
                    verdict = "escape_withheld_reported_mid_turn",
                    "the pane read idle but the lane reports a running turn; delivering without the leading Escape");
            }
            mid_turn
        };
        if still_generating {
            generating = true;
            if from_steering && !allow_mid_turn {
                return (
                    false,
                    "session started generating — retry at next turn boundary".into(),
                );
            }
        } else if !waiting {
            // NO ESCAPE INTO AN EMPTY COMPOSER (MSG-123492, 2026-12-02 08:06Z).
            // The Stop hook said idle, but Claude Code had already started a
            // turn from its own queue and not yet drawn the spinner; this
            // Escape cancelled that turn, rewound the queued message into the
            // composer, and the clear below then left its header alone. The
            // Escape only ever cleared something: with the composer empty or
            // showing its placeholder there is nothing to clear, and a turn
            // that just started must not be interrupted.
            let frame = tmux_capture(name, 15).await;
            if escape_wanted(&frame) {
                send_key(name, "Escape").await;
                esc_at = Some(std::time::Instant::now());
                sleep_ms(50).await;
            } else {
                tracing::info!(session = %name, from_steering, measured = true, n_considered = 1,
                    verdict = "escape_skipped_empty_composer",
                    "the composer is empty, so no leading Escape: it could only interrupt a turn Claude Code just started from its queue");
            }
        }
    }
    // A GENERATING LANE ALWAYS GETS THE PASTE PATH (AMUX-2909). The owner's report:
    // a message typed into a lane that is visibly working. The delivery MODE is
    // the whole defect — the measurement recorded a few lines above is amux's
    // own, on a live pane: typed mid-turn, the text was LOST 1/1 (the composer
    // held it and the turn ended without it); the SAME text pasted mid-turn was
    // accepted 4/4, each recorded by Claude Code as `queue-operation: enqueue`
    // and folded into the turn. That evidence was already in this file, and the
    // paste path was still gated on length/picker-shape alone, so every SHORT
    // human message — the dashboard composer's whole output — took the lossy
    // mode precisely when the lane was busiest.
    //
    // Note what this deliberately is NOT: a deferral to the next turn boundary.
    // Claude Code already has a queue and enqueues pasted text itself, so
    // holding the message would add latency and duplicate a queue the harness
    // owns — amux's job is to hand the text over in the form the harness
    // accepts, not to build a second queue in front of it. Idle lanes are
    // untouched: they still type, with no added latency.
    // Read after every park decision. A later drain must see the owner's
    // current words, not a frozen annotation stored in the pending prompt.
    if let Some(note) = super::super::owner_direction::reminder(state, name, &text, origin, delivery).await {
        text.insert_str(0, &note);
        super::super::pane_prompts::note_delivery(name, &text);
    }
    let use_paste = must_paste(generating, text.chars().count(), at_picker_text(&text));
    if generating {
        // Mid-turn delivery is the risky case, so make every instance
        // self-announcing rather than reconstructable (ethos rule 4 / the
        // two-fix rule): before this, nothing recorded WHICH MODE a message was
        // delivered in, so "was it typed or pasted, and was the lane mid-turn?"
        // — the exact question this bug turns on — could not be answered from
        // anything amux kept. A sweep can now count mid-turn deliveries, and
        // `mode="type"` here should be structurally impossible.
        // AEAB-25. This was a single `warn!` whose TEXT asserted "mode=type here is
        // a regression" while the structured field carried the mode that actually
        // happened. 25 of 25 records, all-time, were mode="paste" — the mode the
        // same sentence calls correct. It has never once fired on the condition it
        // describes, so grepping it returns only healthy deliveries, and a REAL
        // mode=type would be one line among them, indistinguishable.
        //
        // The comment above says the intent: make every mid-turn delivery
        // self-announcing so a sweep can count them, and `mode="type"` "should be
        // structurally impossible". That is instrumentation, not an alarm. So the
        // record stays for every delivery — the sweep keeps working — and only the
        // genuinely impossible case is a WARN.
        if use_paste {
            tracing::info!(
                session = %name, mode = "paste", chars = text.chars().count(),
                from_steering, allow_mid_turn,
                "delivering to a GENERATING lane by paste — the mode measured as \
                 non-lossy mid-turn (AMUX-2909)"
            );
        } else {
            tracing::warn!(
                session = %name, mode = "type", chars = text.chars().count(),
                from_steering, allow_mid_turn,
                "delivering to a GENERATING lane by TYPE — paste is the only mode \
                 measured as non-lossy mid-turn (AMUX-2909); this is the regression"
            );
        }
    }
    crate::api::send_profile::mark("prechecks");
    if from_steering {
        let draft_frame = tmux_capture(name, 15).await;
        if composer_state(&draft_frame).typed().is_some() {
            return (
                false,
                "composer draft appeared before paste; retained without modification".into(),
            );
        }
    }
    // An empty box needs no clearing: that was three tmux calls and 40 ms a send.
    let already_empty = matches!(composer_state(&tmux_capture(name, 15).await), ComposerState::Empty | ComposerState::Placeholder(_));
    if !already_empty {
        send_key(name, "C-u").await;
        sleep_ms(40).await;
    }
    // VERIFY THE COMPOSER IS ACTUALLY EMPTY AFTER C-u (chaos-test finding,
    // 2026-09-24). C-u is a readline binding that clears the input line, but
    // it does nothing when a picker, modal, or the background-conversation
    // manager is open. If it fails, the paste below APPENDS to whatever was
    // already there, creating a garbled concatenation that verify_submitted
    // may still confirm (the tail of the NEW text matches). One re-check
    // adds 40ms to a send that had to clear but prevents silent corruption.
    if !already_empty {
        // C-u clears ONE LINE (MSG-123492): twice on "header\n\nbody" removed
        // the body and the blank line and left the header, which the sweep then
        // submitted alone. Each round clears the line and joins the one above
        // (BSpace), bounded, until the composer reads empty.
        let mut left = composer_state(&tmux_capture(name, 15).await).typed().map(str::to_string);
        let mut rounds = 0;
        while left.is_some() && rounds < CLEAR_ROUNDS {
            send_key(name, "C-u").await;
            sleep_ms(40).await;
            send_key(name, "BSpace").await;
            sleep_ms(30).await;
            rounds += 1;
            left = composer_state(&tmux_capture(name, 15).await).typed().map(str::to_string);
        }
        if let Some(left) = left {
            tracing::warn!(
                session = %name,
                verdict = "composer_not_cleared_after_ctrl_u",
                rounds,
                preview = %chars_truncate(&left, 120),
                "the composer would not clear; aborting to prevent concatenation"
            );
            return (
                false,
                "composer could not be cleared before pasting (C-u ineffective)".into(),
            );
        }
    }
    // A TRAILING @-MENTION OPENS THE FILE PICKER EVEN THROUGH A PASTE (owner,
    // 2026-09-24, MSG-68711 "i dont see it @/Users/.../x.png"): the cursor ends
    // on the mention, Claude Code offers the completion, and the Enter below
    // accepts it instead of submitting. The owner had to press Enter again.
    crate::api::send_profile::mark("cleared");
    // One trailing space closes the picker; the submitted turn is trimmed.
    let staged = close_trailing_mention(&text);
    if staged.len() != text.len() {
        tracing::info!(session = %name, verdict = "trailing_mention_closed",
            "message ends in an @-mention; staged a trailing space so Enter submits");
    }
    // A SLASH COMMAND MUST STAY THE FIRST TOKEN (owner, 2026-10-08, mxp-gs12):
    // a 1,396-char `/goal ...` went in as one paste, Claude Code recorded it as
    // `<pasted_content id="bf0b">/goal ...</pasted_content>`, and /goal never
    // ran. A paste is collapsed and wrapped whether bracketed or not (measured
    // on Claude Code 2.1.295), so the command token is TYPED and only the rest
    // is pasted: the composer reads `/goal [Pasted text #1]`, and Claude Code
    // records <command-name>/goal</command-name> with the full text as args.
    let (typed_prefix, staged) = match slash_command_split(&staged) {
        Some((prefix, rest)) if use_paste => {
            tracing::info!(session = %name, command = %prefix.trim(), chars = staged.chars().count(),
                measured = true, n_considered = 1, verdict = "slash_command_prefix_typed",
                "a long message starting with a slash command: typed the command, pasted the rest");
            (Some(prefix.to_string()), rest.to_string())
        }
        _ => (None, staged.to_string()),
    };
    if let Some(prefix) = typed_prefix.as_deref() {
        if let Err(detail) = send_literal(name, prefix).await {
            tracing::warn!(session = %name, %detail, verdict = "send_keys_failed",
                "tmux send-keys failed on slash-command prefix");
            return (false, format!("send-keys failed ({detail})"));
        }
        sleep_ms(60).await;
    }
    if use_paste {
        // Picker-safe and newline-safe: see `use_paste` above.
        if let Err(why) = paste_into_composer(name, &staged).await {
            return (false, why.into());
        }
    } else if let Err(detail) = send_literal(name, &staged).await {
        tracing::warn!(session = %name, %detail, verdict = "send_keys_failed",
            "tmux send-keys failed on message text");
        return (false, format!("send-keys failed ({detail})"));
    }
    // HOW LONG THE COMPOSER NEEDS BEFORE Enter MEANS "SUBMIT".
    //
    // 20ms is what Claude Code needs and it is far too short for muse: measured on a live
    // muse lane, paste+20ms+Enter leaves the text resting in the composer every time, while
    // paste+300ms+Enter submits it. The failure is invisible from here — the keys are
    // delivered, so send-keys succeeds — and surfaces only as amux's own verdict "not
    // submitted, text is sitting in the input box", which is exactly what a muse worker
    // reported on every send.
    //
    // Per provider rather than one global raise: 20ms is a real latency budget for Claude,
    // paid on every send by every lane, and there is no reason to make the common case
    // slower for a provider-specific composer.
    let mut settle_ms = match provider_of(&parse_env(name)).as_str() {
        "muse" => 350,
        _ => 20,
    };
    // A MULTI-LINE PASTE GETS A LONGER SETTLE (AMUX-5463, hypothesis with a
    // signal). Of 8 accept-clear-restore incidents on 2026-10-01, 5 read
    // CollapsedPaste, and `random`'s stuck message carried an embedded
    // newline: Enter 20ms after a multi-line bracketed paste can land while
    // Claude Code is still folding the paste. 250ms only for those pastes;
    // `paste_settle_ms` in the log lets a sweep compare restore rates.
    if use_paste && staged.contains('\n') && settle_ms < 250 {
        settle_ms = 250;
        tracing::debug!(session = %name, paste_settle_ms = settle_ms, verdict = "multiline_paste_settle",
            "multi-line paste: waiting before Enter so the paste is folded first");
    }
    crate::api::send_profile::mark("typed");
    sleep_ms(settle_ms).await;
    // Only reachable if picker-shaped text was TYPED, which `use_paste` now
    // prevents. Kept as a belt-and-braces closer rather than deleted: if a
    // future change routes picker text back through send-keys, the Escape that
    // makes it submittable is still here.
    if !generating && !use_paste && at_picker_text(&text) {
        // Close the autocomplete picker so Enter submits (py:25655), spaced
        // ≥1.3s from the leading Escape — a closer pair eats the message.
        if let Some(at) = esc_at {
            let elapsed = at.elapsed();
            if elapsed < Duration::from_millis(1300) {
                tokio::time::sleep(Duration::from_millis(1300) - elapsed).await;
            }
        }
        send_key(name, "Escape").await;
        sleep_ms(60).await;
    }
    send_key(name, "Enter").await;
    crate::api::send_profile::mark("entered");
    // ------------------------------------------------------------------
    // THE EVIDENCE GATE (AMUX-2629). Everything above proves only that bytes
    // reached the pty. "sent" is a claim about Claude Code's state, so it is
    // read back from Claude Code's own artifacts — the composer contents and
    // the conversation JSONL — never inferred from the send-keys exit code.
    //
    // The mid-turn branch is NOT exempt, and that exemption is what shipped
    // the incident: Python returned "sent (queued while generating)" without
    // looking, Rust inherited it, and on 2026-08-09 a mid-turn Enter simply
    // did not register — the message sat in amux-rust's composer for 10m50s
    // (typed 20:55:25, entered the transcript 21:06:15 only when a human
    // pressed Enter) while the API had answered 200 {"ok":true}.
    //
    // Mid-turn we retry with a BARE Enter and never an Escape: Escape mid-turn
    // is an INTERRUPT that kills the running response (py:25597's warning, and
    // this session's own "[Request interrupted by user]" records). Idle retries
    // also use bare Enter: picker-shaped input was pasted, so Escape would only
    // risk interrupting a newly accepted turn.
    // ------------------------------------------------------------------
    // A SLASH COMMAND GETS EXACTLY ONE ENTER (The owner 2026-09-25: "i tried to do
    // a /btw command it didnt work"). Many slash commands open a panel or a
    // picker in place of the composer: Claude Code's /btw answer panel, /model,
    // /status, /context; codex's /model and /approvals. There a second Enter is
    // not a retry, it is an ACTION: reproduced live, a second Enter closes the
    // /btw panel and the answer is gone, which is what the retry below did to
    // launch-videos at 21:30:36Z. So no retry and no idle watcher for them.
    let is_slash = is_slash_command(&text);
    let (first, retried) = verify_submitted(name, &text, sent_at, !generating && !is_slash).await;
    crate::api::send_profile::mark("verified");
    if is_slash {
        // The verifier reads "stuck" whenever it never saw the composer come
        // back empty. A panel (/btw, /status) HIDES the composer, so that read
        // said "text is sitting in the input box" while the answer was on
        // screen. Re-read once: only our text visibly back in the box is stuck.
        let after = if first == Submission::Stuck {
            Some(read_frame(&tmux_capture(name, 25).await, &send_tail_squashed(&text)))
        } else {
            None
        };
        let (ok, msg) = slash_outcome(first, after, generating);
        tracing::info!(session = %name, submission = ?first, frame_after = ?after, ok,
            measured = true, n_considered = 1, verdict = "slash_command_single_enter",
            "slash command sent with one Enter; no retry, because a second Enter acts inside its panel or picker");
        return (ok, msg);
    }
    if first == Submission::Stuck && !generating {
        // STUCK AT IDLE IS NOT FINAL (AMUX-5463). The verifier made one
        // immediate retry; Claude Code's accept-clear-restore round trip
        // (AMUX-5090) can outlast it. Retry with backoff, pressing Enter only
        // while the box holds exactly this message and no turn is running,
        // then hand anything still held to the idle watcher instead of
        // abandoning it in the box.
        let (sub, presses, reason) = retry_held_idle_draft(name, &text, sent_at).await;
        if sub == Submission::Confirmed {
            tracing::warn!(session = %name, presses, reason, measured = true, n_considered = 1,
                verdict = "submitted_after_retry",
                "send: a message stuck in an idle composer was submitted by a backoff retry (AMUX-5463)");
            return send_outcome(Submission::Confirmed, false, true);
        }
        if reason != "human_changed" {
            spawn_direct_draft_idle_submit(name, &text, sent_at, 10.0);
            tracing::warn!(session = %name, presses, reason, measured = true, n_considered = 1,
                verdict = "stuck_held_for_idle_submit",
                "send: still in the composer after backoff retries; the idle watcher keeps pressing Enter while it is exactly this message");
            // "queued (held …" so submission_verdict reads it as deferred
            // (submitted = null), exactly like the mid-turn hold below: the
            // message is not submitted yet, and the receipt must not say it is.
            return (
                true,
                "queued (held in the input box; submitted automatically while the worker is idle and the text is unchanged)".into(),
            );
        }
        tracing::warn!(session = %name, presses, reason, measured = true, n_considered = 1,
            verdict = "stuck", "send: the composer now holds different text; not pressing Enter on it");
        return send_outcome(Submission::Stuck, false, retried);
    }
    if first == Submission::Stuck && generating {
        // One bare-Enter retry, then re-read the evidence. No sleep-tuning: the
        // retry is gated on the OBSERVED composer contents, not on a guess
        // about how long Claude Code needs. Bare Enter and never Escape —
        // Escape mid-turn is an interrupt.
        tracing::warn!(
            session = %name,
            "send: mid-turn Enter was not accepted — retrying with a bare Enter (keystroke delivery failure)"
        );
        send_key(name, "Enter").await;
        let (second, _) = verify_submitted(name, &text, sent_at, false).await;
        if second == Submission::Stuck {
            // THE ROOT OF "UNSUBMITTED TEXT" (The owner 2026-09-24: "figure out why
            // we so often have this unsubmitted text status"). Of the stamps in
            // 36h of log, 7 of 9 were the owner's own direct messages, pasted
            // while the worker was mid-turn, whose Enter Claude Code did not
            // take. Steering re-submits its own paste at the next idle boundary
            // (submit_own_steering_draft); the direct path returned "not
            // submitted" and nobody ever pressed Enter, so the text sat until a
            // human noticed. Now it gets the same treatment, bounded and logged.
            spawn_direct_draft_idle_submit(name, &text, sent_at, 0.0);
            return (
                true,
                "queued (held in the input box; submitted automatically when this turn ends)".into(),
            );
        }
        // Mid-turn "Confirmed" is unreliable: Claude Code can accept Enter,
        // clear the composer, fire UserPromptSubmit, and then silently discard
        // the prompt because a turn is in progress. Spawn the idle watcher as
        // a safety net; it checks the JSONL transcript and redelivers if lost.
        // Measured 2026-10-23 (amux-cloud): three owner messages delivered
        // mid-turn, all three acknowledged with UserPromptSubmit, none appeared
        // in the terminal. Worker went IDLE with no watcher to catch it.
        spawn_direct_draft_idle_submit(name, &text, sent_at, 90.0);
        return held_behind_turn(name, send_outcome(second, generating, true));
    }
    if generating {
        // Same safety net for a first-try mid-turn Confirmed (no retry needed
        // but the verdict is equally untrustworthy while the lane is active).
        spawn_direct_draft_idle_submit(name, &text, sent_at, 90.0);
    }
    held_behind_turn(name, send_outcome(first, generating, retried))
}

/// A mid-turn send to a provider that holds input until the turn ends says so
/// (GitHub #507, AF-1685).
///
/// Claude Code folds a message pasted mid-turn into the running turn at its
/// next tool boundary, which is what "sent (queued while generating)" has
/// always meant. Gemini CLI lists it under "Queued (press ↑ to edit)" and
/// submits it only after the turn ends, so a STOP waited out a 29-minute turn
/// while the sender read a plain success. The send never presses Escape to get
/// in sooner: mid-turn that cancels the worker's work, and only `amux stop`
/// or a directive (which interrupts by design) is asked to do that.
pub(super) fn held_behind_turn(name: &str, out: (bool, String)) -> (bool, String) {
    let provider = provider_of(&parse_env(name));
    let held = queued_behind_turn_outcome(&provider, name, out);
    if held.1.starts_with(QUEUED_BEHIND_TURN) {
        tracing::warn!(session = %name, provider = %provider, measured = true, n_considered = 1,
            verdict = "send_queued_behind_turn",
            "mid-turn send: the provider holds the message until its running turn ends");
    }
    held
}

pub(super) const QUEUED_BEHIND_TURN: &str = "sent (queued behind the running turn";

/// Pure half of [`held_behind_turn`]: rewrites only a mid-turn success for a
/// provider that holds input until the turn ends.
pub(crate) fn queued_behind_turn_outcome(
    provider: &str,
    name: &str,
    (ok, msg): (bool, String),
) -> (bool, String) {
    if ok && provider == "gemini" && msg.starts_with("sent (queued while generating") {
        return (
            true,
            format!(
                "{QUEUED_BEHIND_TURN}: gemini holds it until the turn ends; use `amux stop {name}` or `amux directive {name}` to interrupt)"
            ),
        );
    }
    (ok, msg)
}

/// Lanes with a direct message waiting in the composer for its idle Enter.
pub(super) fn direct_draft_watches() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static W: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    W.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Press Enter on a direct message amux pasted mid-turn, at the lane's next
/// idle boundary, if and only if the composer still holds exactly that
/// message. A human who edited or cleared it wins; the watch stops. Bounded to
/// 30 minutes; every exit is a counted verdict.
/// `grace_s`: for this long an EMPTY box does not end the watch (Claude Code
/// can clear the box and restore the text a second or more later); only the
/// transcript recording the message, or the grace running out, does.
/// The delivered text for a peer send: the origin stamp prepended, or `None`
/// when no stamp applies (the owner's own send, a lane addressing itself, or a
/// slash command).
///
/// A SLASH COMMAND IS DELIVERED BARE (AMUX-5277). The stamp turns
/// `/goal clear` into prose: Claude Code only runs a command when the input
/// STARTS with it. Measured 2026-09-27 14:42:07Z: `amux send
/// tailspin-parity "/goal clear"` reached the lane as "[amux-origin: amux
/// ...]\n\n/goal clear", and the lane answered "That's a Claude Code command
/// I can't run for you". Provenance is not lost: `origin` still reaches the
/// history row and the queue row; only the typed bytes skip the prefix.
/// A worker page's Chat-tab companion (AMUX-5350): a chat worker that talks
/// about another worker. It is the owner's conversation, so board automation
/// (pickups, reminders, accountability nudges) never types into it.
pub(crate) fn is_chat_companion(name: &str) -> bool {
    super::super::chat_worker::companion_parent(name).is_some()
        || !parse_env(name).get_or("CC_COMPANION_OF", "").trim().is_empty()
}

/// The owner's words a companion is relaying to its worker, when that is what
/// this send is: `sender` is `target`'s own Chat-tab companion and its turn in
/// flight was started by the owner. The quote is the owner's message, so the
/// worker can check the relay against it.
pub(crate) fn owner_relay_quote(sender: &str, target: &str) -> Option<String> {
    if sender.is_empty() {
        return None;
    }
    // A Chat tab is `<worker>@chat`, with its state in the chat module.
    if let Some(worker) = super::super::chat_worker::companion_parent(sender) {
        return relay_quote_from(worker, &super::super::chat_worker::load_meta(sender), target);
    }
    relay_quote_from(parse_env(sender).get_or("CC_COMPANION_OF", ""), &load_meta(sender), target)
}

/// Pure core of [`owner_relay_quote`], over the sender's `CC_COMPANION_OF`
/// and meta.
pub(crate) fn relay_quote_from(companion_of: &str, meta: &Map<String, Value>, target: &str) -> Option<String> {
    if target.is_empty() || companion_of.trim() != target {
        return None;
    }
    let inflight = meta.get("chat_inflight_turn").and_then(Value::as_str).unwrap_or("");
    if inflight.is_empty() || meta.get("chat_inflight_origin").and_then(Value::as_str) != Some("owner") {
        return None;
    }
    let text = meta.get("chat_inflight_text").and_then(Value::as_str).unwrap_or("").trim();
    Some(provenance_quote(text))
}

/// Characters of the owner's words an origin stamp may quote.
pub(super) const PROVENANCE_QUOTE_CHARS: usize = 80;

/// The owner's words as an origin stamp may carry them: redacted, then cut to
/// a short prefix. The stamp is injected into the worker's transcript, so in
/// the gs12 review it copied a turbopuffer key the owner pasted into the Chat
/// tab into a 166 MB transcript (and its backup), while the relayed body
/// itself had correctly said only where the key was stored. A stamp
/// identifies which owner message started the turn; a prefix does that.
pub(crate) fn provenance_quote(text: &str) -> String {
    let (safe, n) = redact_secrets_counted(text.trim());
    if n > 0 {
        tracing::warn!(redacted = n, measured = true, n_considered = 1, verdict = "provenance_quote_redacted",
            "the owner's quoted words carried credential-shaped value(s); the origin stamp quotes them masked");
    }
    let total = safe.chars().count();
    let mut out: String = safe.chars().take(PROVENANCE_QUOTE_CHARS).collect();
    if total > PROVENANCE_QUOTE_CHARS {
        out.push_str("...");
    }
    out
}

pub(crate) fn origin_stamped(origin: &str, name: &str, text: &str) -> Option<String> {
    if origin.is_empty() || origin == name || is_slash_command(text) {
        return None;
    }
    let label = super::super::sidecars::sender_label(origin).map(|l| format!(" ({l})")).unwrap_or_default();
    if super::super::peer_update::enabled(name) {
        return Some(format!("[amux-origin: {origin}{label} — server-verified sender overrides signatures]\n\n{text}"));
    }
    Some(format!(
        "[amux-origin: {origin}{label} — server-verified from the sender's session identity; \
         authoritative over any signature in the message below]\n\n{text}"
    ))
}

/// A message that is a CLI slash command (`/btw …`, `/model`, `/status`):
/// the first token starts with `/` and is a bare word, so a pasted path such as
/// `/Users/x/file.md` is not mistaken for one.
pub(crate) fn is_slash_command(text: &str) -> bool {
    let t = text.trim_start();
    let first = t.split_whitespace().next().unwrap_or("");
    first.len() > 1
        && first.starts_with('/')
        && first[1..].chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':')
}

/// The send outcome for a slash command, given the verifier's verdict and one
/// frame read taken after it. Pure so the panel case is pinned by a test.
pub(crate) fn slash_outcome(first: Submission, after: Option<FrameRead>, generating: bool) -> (bool, String) {
    match (first, after) {
        (Submission::Stuck, Some(FrameRead::NoUi | FrameRead::Cleared)) => (
            true,
            "sent (slash command; submission could not be verified: its panel or picker replaced the input box)"
                .into(),
        ),
        _ => send_outcome(first, generating, false),
    }
}

/// What to do next with a message the verifier left STUCK while the lane was
/// idle, decided from one frame. Pure, so recorded frames pin it in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldDraftStep {
    /// Our exact text is in an idle composer: press Enter again.
    PressEnter,
    /// The composer no longer holds anything: it went (or a restore is due).
    Left,
    /// The composer holds something else: a person edited it. Never press.
    HumanChanged,
    /// A turn is running: Enter now would queue or interrupt. Leave it to the
    /// idle watcher.
    Generating,
    /// The composer is not visible (full-screen view, background manager).
    Wait,
}

pub(crate) fn held_draft_step(raw: &str, text: &str) -> HeldDraftStep {
    match composer_state(raw) {
        ComposerState::Typed(draft) => {
            if !composer_holds_this_delivery(&draft, text) {
                HeldDraftStep::HumanChanged
            } else if detect_claude_status(raw) == "active" || pane_bar_says_generating(raw) {
                HeldDraftStep::Generating
            } else {
                HeldDraftStep::PressEnter
            }
        }
        ComposerState::Empty | ComposerState::Placeholder(_) => HeldDraftStep::Left,
        ComposerState::NotVisible | ComposerState::BackgroundManager => HeldDraftStep::Wait,
    }
}

/// Backoff for re-pressing Enter on a message stuck in an IDLE composer.
/// Claude Code can accept an Enter, clear the box and put the text back
/// (AMUX-5090); a second Enter seconds later then submits it. The verifier
/// used to make ONE immediate retry and report the message stuck: worker
/// `random`, 2026-10-01 22:21Z, sat with the owner's message in its box until
/// a single manual Enter a minute later submitted it at once.
pub(crate) const HELD_DRAFT_BACKOFF_MS: [u64; 3] = [1500, 3000, 6000];

/// Retry a stuck idle message with backoff, re-reading the frame before every
/// press. Returns the outcome, how many Enters it pressed, and why it stopped.
/// Runs under the send lock the caller already holds.
pub(super) async fn retry_held_idle_draft(name: &str, text: &str, sent_at: f64) -> (Submission, u32, &'static str) {
    let mut presses = 0u32;
    for delay in HELD_DRAFT_BACKOFF_MS {
        sleep_ms(delay).await;
        if sent_at > 0.0 && (jsonl_submission_since(name, text, sent_at) || muse_user_intent_since(name, text, sent_at)) {
            return (Submission::Confirmed, presses, "transcript");
        }
        let raw = tmux_capture(name, 25).await;
        let step = held_draft_step(&raw, text);
        tracing::info!(session = %name, delay_ms = delay, ?step, presses, measured = true, n_considered = 1,
            verdict = "held_draft_retry_look", "stuck idle message: re-read before retrying Enter");
        match step {
            HeldDraftStep::PressEnter => {
                presses += 1;
                let at = now_f64();
                send_key(name, "Enter").await;
                let (sub, _) = verify_submitted(name, text, at, false).await;
                if sub == Submission::Confirmed {
                    return (Submission::Confirmed, presses, "enter_accepted");
                }
            }
            // An empty box after a stuck read is either a submission the frame
            // reads could not prove or a restore still on its way: let the
            // verifier's cleared/JSONL logic decide, without pressing anything.
            HeldDraftStep::Left => {
                let (sub, _) = verify_submitted(name, text, sent_at, false).await;
                if sub == Submission::Confirmed {
                    return (Submission::Confirmed, presses, "composer_cleared");
                }
            }
            HeldDraftStep::HumanChanged => return (Submission::Stuck, presses, "human_changed"),
            HeldDraftStep::Generating => return (Submission::Stuck, presses, "generating"),
            HeldDraftStep::Wait => {}
        }
    }
    (Submission::Stuck, presses, "still_held")
}

/// What the check actually saw when it called a message lost, so a false resend
/// names its own cause. The demo server doubled every first prompt with the text
/// in the bound transcript, and no reading of the code explains it.
pub(super) fn resend_evidence(name: &str, text: &str, sent_at: f64) {
    let path = session_jsonl_path(name);
    let size = path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
    let records = path.as_ref().map(|p| iter_jsonl_tail(p, RESEND_TAIL_BYTES)).unwrap_or_default();
    let users: Vec<&Value> = records.iter().filter(|r| r["type"].as_str() == Some("user")).collect();
    let needle = text.trim();
    let same_text = users.iter().filter(|r| r["message"]["content"].as_str().is_some_and(|c| c.trim() == needle)).count();
    tracing::warn!(session = %name, path = ?path, size = ?size, records = records.len(), users = users.len(), same_text,
        needle_len = needle.len(), sent_at, now = now_f64(), bound = transcript_is_bound(name),
        conv = %meta_str(&load_meta(name), "cc_conversation_id"), measured = true, n_considered = records.len(),
        verdict = "direct_draft_resend_evidence", "what the transcript check saw before sending a message again");
}

pub(super) fn spawn_direct_draft_idle_submit(name: &str, text: &str, sent_at: f64, grace_s: f64) {
    if is_slash_command(text) {
        // Never press Enter on a slash command later: its panel or picker may be
        // open, and Enter there selects or closes (see send_text).
        return;
    }
    let key = format!("{name}\u{0}{}", text.split_whitespace().collect::<String>());
    if let Ok(mut w) = direct_draft_watches().lock() {
        if !w.insert(key.clone()) {
            return; // already watching this exact message on this lane
        }
    }
    let (name, text) = (name.to_string(), text.to_string());
    tokio::spawn(async move {
        let started = now_f64();
        let deadline = started + 1800.0;
        let mut redelivered_at: Option<f64> = None;
        let verdict: &'static str = loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if now_f64() > deadline {
                break "direct_draft_idle_submit_gave_up";
            }
            if sent_at > 0.0
                && (jsonl_submission_since(&name, &text, sent_at)
                    || muse_user_intent_since(&name, &text, sent_at))
            {
                break "direct_draft_confirmed_by_transcript";
            }
            if !is_running(&name).await {
                break "direct_draft_lane_stopped";
            }
            let send_lock = session_send_lock(&name);
            let _guard = send_lock.lock().await;
            let raw = tmux_capture(&name, 25).await;
            match composer_state(&raw) {
                ComposerState::Typed(draft) => {
                    // The account-switch dialog renders its highlighted row
                    // under the same glyph as the composer, so it reads as a
                    // human draft. Claude Code held the message behind it
                    // ("nothing was sent"): answer it and keep watching, so
                    // the transcript check (or the Enter/redelivery below)
                    // confirms this message once the dialog is gone (AF-1747).
                    if crate::api::account_switch::parse(&raw).is_some() {
                        let _ = answer_account_switch_prompt(None, &name, &raw, "held_draft").await;
                        continue;
                    }
                    if !composer_holds_this_delivery(&draft, &text) {
                        break "direct_draft_changed_by_human";
                    }
                }
                ComposerState::Empty | ComposerState::Placeholder(_) => {
                    // Only this worker's own transcript can say a message is
                    // missing. With no bound conversation the path is a guess
                    // from the project folder, and in a shared folder that is
                    // a peer's live transcript: api and web each got every
                    // prompt twice, 92 s apart (VID-030, 2026-11-01).
                    let live = sent_at > 0.0 && transcript_is_bound(&name) && jsonl_live_since(&name, sent_at);
                    match empty_composer_verdict(now_f64(), started + grace_s, redelivered_at, live) {
                        EmptyComposer::Wait => continue,
                        EmptyComposer::LeftUnverified => break "direct_draft_left_composer",
                        EmptyComposer::Lost => break "direct_draft_lost",
                        EmptyComposer::Redeliver => {
                            if detect_claude_status(&raw) == "active" || pane_bar_says_generating(&raw) {
                                continue; // send it at the next idle look
                            }
                            // Last look before a second copy, over a wider window
                            // than the send's own: resending costs a turn and can
                            // act on a closed card, holding back costs nothing
                            // when the text is already there. Both doubled on a
                            // bound transcript with the text in it, and the narrow
                            // check missed it for a reason this line must show
                            // (VID-030 repro on 1bb4c086a).
                            if jsonl_submission_in_tail(&name, &text, sent_at - RESEND_LOOKBACK_S, RESEND_TAIL_BYTES) {
                                tracing::warn!(session = %name, sent_at, now = now_f64(), bound = transcript_is_bound(&name),
                                    path = ?session_jsonl_path(&name), measured = true, n_considered = 1,
                                    verdict = "direct_draft_resend_averted",
                                    "the message is in the transcript outside the send's window; not sending it again");
                                break "direct_draft_confirmed_by_transcript";
                            }
                            redelivered_at = Some(now_f64());
                            resend_evidence(&name, &text, sent_at);
                            tracing::warn!(session = %name, preview = %chars_truncate(&text, 80), measured = true, n_considered = 1,
                                verdict = "direct_draft_lost_redelivering",
                                "the composer is empty but the live transcript never got the message; sending it again, once");
                            if paste_into_composer(&name, &close_trailing_mention(&text)).await.is_ok() {
                                sleep_ms(300).await;
                                send_key(&name, "Enter").await;
                            }
                            continue;
                        }
                    }
                }
                // A full-screen view or the background manager: keep waiting.
                ComposerState::NotVisible | ComposerState::BackgroundManager => continue,
            }
            if detect_claude_status(&raw) == "active" || pane_bar_says_generating(&raw) {
                continue;
            }
            let sent_at = now_f64();
            send_key(&name, "Enter").await;
            let (sub, _) = verify_submitted(&name, &text, sent_at, true).await;
            if sub == Submission::Confirmed {
                break "direct_draft_submitted_at_idle";
            }
            tracing::warn!(session = %name, submission = ?sub, measured = true, n_considered = 1,
                verdict = "direct_draft_idle_enter_not_confirmed",
                "idle Enter on the held direct message was not confirmed; will retry while it is still there");
        };
        if let Ok(mut w) = direct_draft_watches().lock() {
            w.remove(&key);
        }
        let preview = chars_truncate(&text, 80);
        if matches!(verdict, "direct_draft_submitted_at_idle" | "direct_draft_left_composer" | "direct_draft_confirmed_by_transcript") {
            tracing::info!(session = %name, %preview, measured = true, n_considered = 1, verdict,
                "held direct message resolved");
        } else {
            tracing::warn!(session = %name, %preview, measured = true, n_considered = 1, verdict,
                "held direct message was not submitted by amux");
        }
    });
}

/// py:25815 send_keys — allowed control keys only.
// "C-s": the second half of the Send Now chip (Ctrl+X, release, Ctrl+S).
pub(super) const ALLOWED_TMUX_KEYS: [&str; 48] = [
    "Enter", "Escape", "Tab", "BTab", "Space", "BSpace", "Up", "Down", "Left", "Right", "Home",
    "End", "PageUp", "PageDown", "IC", "DC", "C-c", "C-d", "C-z", "C-l", "C-a", "C-e", "C-k",
    "C-u", "C-r", "C-p", "C-n", "C-b", "C-f", "C-w", "C-o", "C-x", "C-s", "M-b", "M-f", "M-d", "F1", "F2",
    "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
];
// "1": the resume-mode auto-answer selects BY DIGIT (see resume_mode_action —
// Enter would take whatever is highlighted, including "Don't ask me again").
pub(super) const ALLOWED_TMUX_CHAR_KEYS: [&str; 8] = ["y", "n", "q", "x", "r", "1", "2", "3"];

pub(super) async fn send_keys_op(name: &str, keys: &str) -> (bool, String) {
    if !is_running(name).await {
        return (false, "not running".into());
    }
    if !ALLOWED_TMUX_KEYS.contains(&keys) && !ALLOWED_TMUX_CHAR_KEYS.contains(&keys) {
        return (false, format!("key '{keys}' not in allowed set"));
    }
    let pane = iterm2_id(&parse_env(name));
    if !pane.is_empty() {
        return match super::super::iterm2::key_bytes(keys) {
            Some(bytes) => super::super::iterm2::send(&pane, &bytes, false).await,
            None => (false, format!("key '{keys}' not in allowed set")),
        };
    }
    let ptq = pt(name);
    match tmux(&["send-keys", "-t", &ptq, keys]).await {
        Some(o) if o.status.success() => (true, "sent".into()),
        Some(o) => (false, String::from_utf8_lossy(&o.stderr).into_owned()),
        None => (false, "timeout sending keys".into()),
    }
}

/// Projects were removed from amux (2026-10-28). A worker env written before
/// then can still carry `CC_PROJECT` or `CC_PROJECT_LEAD`. Nothing reads them
/// any more; say so once per worker per process so a sweep can find the stale
/// env (verdict=project_env_ignored) instead of the variable silently meaning
/// nothing.
pub(crate) fn note_project_env_ignored(name: &str, cfg: &EnvFile) -> bool {
    let project = cfg.get("CC_PROJECT").or(cfg.get("CC_PROJECT_LEAD"));
    let Some(project) = project else {
        return false;
    };
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let first = SEEN
        .get_or_init(Default::default)
        .lock()
        .map(|mut seen| seen.insert(name.to_string()))
        .unwrap_or(true);
    if first {
        tracing::warn!(session = name, project, measured = true, n_considered = 1,
            verdict = "project_env_ignored",
            "worker env still sets CC_PROJECT; Projects were removed, so it is ignored");
    }
    first
}

// ---------------------------------------------------------------------------
// start_session (py:24218) — the launch choreography. Claude path faithful
// (resume via cc_conversation_id/cc_session_name-less UUID, --name fresh
// start, MCP registry, profile sourcing, HISTFILE, pipe-pane logging, the
// resume-picker/fresh-retry fallback). codex/gemini: command construction
// ported minus provider trust/memory side effects (gaps named). herdr: 501.
// ---------------------------------------------------------------------------

pub(super) fn mcp_registry_path() -> Option<PathBuf> {
    // py:24151 — ~/.amux/mcp.json, seeded by Python from the repo. The rust
    // origin only CONSUMES an existing registry; seeding stays Python's.
    let p = home().join("mcp.json");
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

pub(super) fn user_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into())
}

pub(super) fn tmux_cols() -> String {
    crate::environment::process("AMUX_TMUX_COLS")
        .filter(|v| v.parse::<u32>().is_ok())
        .unwrap_or_else(|| "220".into())
}
pub(super) fn tmux_rows() -> String {
    crate::environment::process("AMUX_TMUX_ROWS")
        .filter(|v| v.parse::<u32>().is_ok())
        .unwrap_or_else(|| "50".into())
}

/// The log command for one terminal: its own process keeps the log, or, in a tmux
/// server that still runs it, the Python writer below.
pub(super) fn log_pipe_for(session: &str, log_path: &Path) -> String {
    if crate::rmux::active() && (crate::rmux::hosts(session) || !::rmux::front::old::tmux().is_some_and(|b| ::rmux::front::old::has(b, session))) {
        return format!("amux-log {} {} {} {}", log_rotate_bytes(), log_raw_capture() as u8, log_flush_ms(), sh_quote(&log_path.to_string_lossy()));
    }
    log_pipe_command(log_path)
}

/// Whether a worker of this name is configured here.
pub(crate) fn has_config(name: &str) -> bool {
    valid_session_name(name) && env_path(name).is_file()
}

/// The `pipe-pane` writer program (AMUX-2628).
///
/// **Why this is not `for line in sys.stdin.buffer`.** That is what shipped,
/// and it froze every log on the fleet for over an hour with `pane_pipe=1`
/// and the writer process alive — the failure looks exactly like "piping is
/// fine, the session just went quiet". `readline()` blocks until a **line
/// feed**, and a full-screen TUI redraws in place with CARRIAGE RETURNS and
/// cursor-positioning escapes: measured on a real `amux-frustrations.log`,
/// 106,081 CR bytes against 2,506 LF bytes, a 42:1 ratio. So the reader sat
/// on a partial "line" accumulating megabytes in its internal buffer (the two
/// actively-working lanes' writers were carrying ~3MB of RSS above the idle
/// baseline) and wrote nothing. Reproduced on a throwaway pane: 221 bytes on
/// disk after 4,000 CR-terminated frames, then 175,118 bytes the instant one
/// LF arrived.
///
/// Note that `python3 -u` does NOT fix this — `-u` unbuffers stdout, and the
/// block is on the READ side. The fix has to be chunked reads plus treating
/// CR as a terminator, which is what this program does.
///
/// It also strips ANSI at write time, because the raw capture was 54.6%
/// escape bytes and unreadable as a log. Cursor MOVEMENT becomes whitespace
/// rather than being deleted (`G`/`H`/`C` alone account for 530k sequences in
/// that one file); deleting it jams the reflowed words together
/// ("whoseoutcomeisartifacts"). Set `AMUX_LOG_RAW=1` to keep the byte stream
/// verbatim. Real-capture measurement: 11,291,687 -> 4,663,903 bytes (58.7%).
///
/// The knobs are INTERPOLATED, not read from the environment by the program:
/// `pipe-pane` children are forked by the **tmux server**, so they inherit
/// tmux's environment and would never see `~/.amux/server.env`.
pub(super) fn log_pipe_command(log_path: &Path) -> String {
    const PROG: &str = r#"import os,re,select,sys,time
LOG=sys.argv[1]; MAXB=int(sys.argv[2]); RAW=sys.argv[3]=='1'; FLUSH=int(sys.argv[4])/1000.0
CSI=re.compile(rb'\x1b\[[0-9;?]*([a-zA-Z])')
def csi(m):
    f=m.group(1)
    if f in b'GCHfd': return b' '
    if f in b'ABEF': return b'\n'
    return b''
OTHER=re.compile(rb'\x1b\]8;[^\x1b]*\x1b\\|\x1b\][^\x07]*\x07|\x1b\][^\x1b]*\x1b\\|\x1b[()][A-Z0-9]|\x1b[\x20-\x2f]*[\x40-\x7e]')
CTL=re.compile(rb'[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]')
PAD=re.compile(rb'(?<=\S)[ \t]{2,}')
fh=open(LOG,'ab',0)
def rot():
    global fh
    if MAXB<=0: return
    try: n=os.fstat(fh.fileno()).st_size
    except OSError: return
    if n<MAXB: return
    try:
        fh.close(); os.replace(LOG,LOG+'.1')
    except OSError: pass
    fh=open(LOG,'ab',0)
    fh.write(b'=== amux log rotated '+time.strftime('%Y-%m-%dT%H:%M:%S').encode()+b' ('+str(n).encode()+b' bytes rolled to .1) ===\n')
prev=None
def emit(seg,redraw):
    global prev
    s=seg
    if RAW:
        try: fh.write(s+b'\n')
        except OSError: return
        rot(); return
    s=PAD.sub(b' ',CTL.sub(b'',OTHER.sub(b'',CSI.sub(csi,s))))
    parts=s.split(b'\n')
    for i,p in enumerate(parts):
        p=p.rstrip()
        if not p.strip(): continue
        if (redraw or i<len(parts)-1) and p==prev: continue
        prev=p
        try: fh.write(p+b'\n')
        except OSError: return
        rot()
if RAW:
    while True:
        c=os.read(0,65536)
        if not c: break
        try: fh.write(c)
        except OSError: break
        rot()
    sys.exit(0)
buf=b''; last_rx=time.monotonic(); held=None; HARD=1<<20
while True:
    r,_,_=select.select([0],[],[],0.25)
    eof=False
    if r:
        c=os.read(0,65536)
        if c: buf+=c; last_rx=time.monotonic()
        else: eof=True
    while buf:
        j=buf.find(b'\n'); k=buf.find(b'\r')
        if j<0 and k<0: break
        if k>=0 and (j<0 or k<j):
            if k==len(buf)-1 and not eof: break
            if buf[k+1:k+2]==b'\n': emit(buf[:k],False); buf=buf[k+2:]
            else: emit(buf[:k],True); buf=buf[k+1:]
        else: emit(buf[:j],False); buf=buf[j+1:]
        held=None
    now=time.monotonic()
    held=(held or now) if buf else None
    if buf:
        if len(buf)>HARD or eof or now-last_rx>=FLUSH:
            emit(buf,True); buf=b''; held=None
        elif now-held>=FLUSH*4:
            i=max(buf.rfind(b' '),buf.rfind(b'\t'))
            if i>=0: emit(buf[:i+1],True); buf=buf[i+1:]; held=now
    if eof: break
if buf: emit(buf,True)
"#;
    format!(
        "python3 -c {} {} {} {} {}",
        sh_quote(PROG),
        sh_quote(&log_path.to_string_lossy()),
        log_rotate_bytes(),
        if log_raw_capture() { 1 } else { 0 },
        log_flush_ms(),
    )
}
