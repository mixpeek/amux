use super::*;

/// A lane's subagents, from `~/.claude/projects/<proj>/<conv-uuid>/subagents/`.
///
/// The parent conversation's owner resolves through [`conversation_owner`] —
/// meta claim first, last title record second — the same resolution the
/// token-ledger indexer and the fleet's subagent-activity scan use,
/// deliberately not a second one (it WAS a first-line read here, which
/// attributed the `amux` lane's subagents to its pre-rename name).
///
/// A subagent's own first record is a `fork-context-ref` (agentId,
/// parentSessionId, contextLength); the handed-down task carries
/// `subagent_type` and a human-readable `description`. Both are reported when
/// present and omitted when not — a made-up label is worse than none in a
/// switcher, because it cannot be told from a real one.
pub(crate) fn session_subagents(name: &str, selected: Option<(&str, &str)>) -> Value {
    // A terminal follows the current conversation, not every historical fork.
    // Resolve once instead of scanning the whole fleet on each output poll.
    let conversations: Vec<PathBuf> = session_jsonl_path(name).into_iter().collect();
    session_subagents_from(&conversations, name, selected)
}

pub(super) fn session_subagents_from(
    conversations: &[PathBuf],
    name: &str,
    selected: Option<(&str, &str)>,
) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let claims = conversation_claims();
    for conv in conversations {
        if conversation_owner(conv, &claims) != name {
            continue;
        }
        let stem = conv
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let dir = conv.with_extension("").join("subagents");
        let Ok(agents) = std::fs::read_dir(&dir) else {
            continue;
        };
        for a in agents.flatten() {
            let p = a.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let agent = p.file_stem().and_then(|v| v.to_str()).unwrap_or("");
            if let Some((wanted_agent, wanted_conversation)) = selected {
                // Select only among this worker's owned conversations. No
                // caller-controlled filesystem path, and identical child
                // names in different conversations cannot cross-link.
                if agent != wanted_agent || stem != wanted_conversation {
                    continue;
                }
                let output =
                    render_transcript_records(iter_jsonl_tail(&p, 5_000_000), 300_000, false);
                tracing::debug!(session = name, agent, conversation = %stem,
                    verdict = "subagent-output", bytes = output.len(), "read subagent transcript");
                return json!({"session":name,"agent":agent,"conversation":stem,
                    "output":output,"source":"transcripts"});
            }
            let meta = p.metadata().ok();
            let modified = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let (kind, description, turns) = subagent_head(&p);
            let (kind, description) = subagent_meta(&p.with_extension("meta.json"), kind, description);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let silent_s = (now - modified).max(0);
            let (state, waiting_on) = if silent_s <= SUBAGENT_STATE_WINDOW_S {
                subagent_state(&iter_jsonl_tail(&p, 64 * 1024), silent_s, subagent_silent_after_s())
            } else {
                (None, None)
            };
            if state == Some("silent") {
                warn_subagent_silent(name, &stem, agent, silent_s, waiting_on.as_deref());
            }
            out.push(json!({
                "state": state,
                "waiting_on": waiting_on,
                "silent_s": state.map(|_| silent_s),
                "id": p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                "conversation": stem,
                "type": kind,
                "description": description,
                "turns": turns,
                "last_active": modified,
                "bytes": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            }));
        }
    }
    if selected.is_some() {
        tracing::warn!(
            session = name,
            verdict = "subagent-output-missing",
            "selected subagent is not in this worker's owned transcripts"
        );
        return json!({"session":name,"error":"Subagent transcript not found for this worker"});
    }
    // Most recently active first: a switcher is read to jump to what is moving.
    out.sort_by_key(|v| -(v["last_active"].as_i64().unwrap_or(0)));
    json!({"session": name, "subagents": out, "source": "transcripts"})
}

/// Claude Code writes `<agent>.meta.json` beside each transcript with the
/// spawning call's `agentType` and `description`. Those outrank the head scan,
/// which can pick up a `description` key from a tool schema in the forked
/// context (every mxp-gs12 subagent read "Create a doc, or apply several
/// operations..." that way).
pub(super) fn subagent_meta(meta: &Path, kind: Value, description: Value) -> (Value, Value) {
    let Some(m) = std::fs::read(meta).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return (kind, description);
    };
    let pick = |key: &str, fallback: Value| match m[key].as_str() {
        Some(v) if !v.is_empty() => json!(v),
        _ => fallback,
    };
    (pick("agentType", kind), pick("description", description))
}

/// Subagents older than this are not classified; `state` is null for them.
pub(super) const SUBAGENT_STATE_WINDOW_S: i64 = 7 * 86_400;

/// How long an unfinished subagent may go without writing before it reads as
/// silent. `AMUX_SUBAGENT_SILENT_S` overrides the 30-minute default.
pub(super) fn subagent_silent_after_s() -> i64 {
    crate::environment::process("AMUX_SUBAGENT_SILENT_S")
        .and_then(|v| v.parse().ok())
        .filter(|v: &i64| *v > 0)
        .unwrap_or(1800)
}

/// (state, waiting_on) from a subagent transcript's tail. A subagent has
/// finished when its last conversational record is an assistant reply with no
/// tool call. Anything else is unfinished: `running` while it keeps writing,
/// `silent` once it has not written for `silent_after_s`. Claude Code can show
/// such a subagent as running for hours (MSG-90283); silence is what amux can
/// measure, and `waiting_on` says whether a tool or the model owes the next
/// record, since a long tool call is silent without being stuck.
///
/// Newer Claude Code ends a subagent with a `SubagentHandback` tool call
/// ("Report delivered to your caller"), so its transcript ends on a tool
/// result. That is a finish too; reading it as waiting on the model listed
/// every finished subagent of an idle worker as silent (owner, 2026-10-27:
/// "there's no sub agents", lakeshore-demo showing 7 silent).
pub(super) fn subagent_state(tail: &[Value], silent_s: i64, silent_after_s: i64) -> (Option<&'static str>, Option<String>) {
    let handed_back = tail
        .iter()
        .rev()
        .find(|r| r["type"] == "assistant")
        .and_then(|r| r["message"]["content"].as_array())
        .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_use" && b["name"] == "SubagentHandback"));
    if handed_back {
        return (Some("finished"), None);
    }
    let Some(last) = tail
        .iter()
        .rev()
        .find(|r| matches!(r["type"].as_str(), Some("assistant" | "user")))
    else {
        return (None, None);
    };
    let blocks = last["message"]["content"].as_array().cloned().unwrap_or_default();
    let tool = blocks
        .iter()
        .rev()
        .find(|b| b["type"] == "tool_use")
        .map(|b| b["name"].as_str().unwrap_or("unknown").to_string());
    if last["type"] == "assistant" && tool.is_none() {
        return (Some("finished"), None);
    }
    let waiting_on = Some(tool.map(|t| format!("tool:{t}")).unwrap_or_else(|| "model".to_string()));
    let state = if silent_s >= silent_after_s { "silent" } else { "running" };
    (Some(state), waiting_on)
}

/// One WARN per silent subagent per server process, so a sweep of
/// `server-rs.log` counts them without a listing poll repeating each one.
pub(super) fn warn_subagent_silent(session: &str, conversation: &str, agent: &str, silent_s: i64, waiting_on: Option<&str>) {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    let key = format!("{conversation}:{agent}");
    let fresh = SEEN
        .get_or_init(Default::default)
        .lock()
        .map(|mut s| s.insert(key))
        .unwrap_or(false);
    if fresh {
        tracing::warn!(session, conversation, agent, silent_s, waiting_on = waiting_on.unwrap_or(""),
            measured = true, n_considered = 1, verdict = "subagent_silent",
            "an unfinished subagent has stopped writing its transcript");
    }
}

/// (subagent_type, description, turn count). Scans only the head of the file —
/// the fork boilerplate is in the first few records and some of these are tens
/// of MB.
pub(super) fn subagent_head(path: &Path) -> (Value, Value, i64) {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(path) else {
        return (Value::Null, Value::Null, 0);
    };
    let mut kind = Value::Null;
    let mut desc = Value::Null;
    let mut turns = 0i64;
    for (i, line) in std::io::BufReader::new(f).lines().enumerate() {
        let Ok(line) = line else { break };
        turns += 1;
        if i > 12 || (!kind.is_null() && !desc.is_null()) {
            // Keep counting turns cheaply once the head is parsed.
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let blob = v.to_string();
        for key in ["subagent_type", "subagentType", "agentType"] {
            if kind.is_null() {
                if let Some(x) = json_str_after(&blob, key) {
                    kind = json!(x);
                }
            }
        }
        if desc.is_null() {
            if let Some(x) = json_str_after(&blob, "description") {
                desc = json!(x);
            }
        }
    }
    (kind, desc, turns)
}

/// `"key": "value"` out of a serialized record. The task metadata is nested
/// inside tool-use content blocks whose shape Claude Code changes freely, so a
/// typed struct here would silently stop matching; this degrades to None
/// instead, which the caller reports as an absent label rather than a wrong one.
pub(super) fn json_str_after(blob: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let i = blob.find(&pat)? + pat.len();
    let rest = blob[i..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let v = &rest[..end];
    (!v.is_empty() && v.len() <= 200).then(|| v.to_string())
}

/// GET /api/debug/needsyou-digest — the fleet-wide needs:you queue, oldest
/// first, capped.
///
/// AF-510: 506 needs:you cards named the owner as the blocker and nothing told
/// him — the only reminder that exists (`needsyou.renag` in board_drive.rs)
/// nags the LANE that filed the ask, never the human who owes the answer.
/// This is the PRODUCER half of the fix: what the digest would say, computed
/// and testable, independent of which channel eventually carries it to him.
///
/// DELIBERATELY NOT WIRED TO A DELIVERY CHANNEL. Which channel — email,
/// dashboard, push once it is repaired — is the owner's call (ethos rule 8), and
/// per CLAUDE.md both urgent channels are currently degraded, so the choice
/// is not a detail to default past. This endpoint is read-only and pull-based
/// on purpose: it changes nothing about what reaches him until that decision
/// lands and something is pointed at it.
///
/// `cap` defaults to 20 (`AMUX_NEEDSYOU_DIGEST_CAP`) — small enough to skim,
/// which matters because autofix.rs's own comment records what "show
/// everything newly visible" costs: "the owner digest emitted 92 cards in one
/// SMS". `n_considered` is the TRUE fleet-wide total before capping, not the
/// length of the array returned, so a capped digest never quietly reads as
/// complete (ethos rule 4).
pub(super) async fn debug_needsyou_digest(State(state): State<AppState>, RawQuery(q): RawQuery) -> Response {
    let params = parse_qs(q.as_deref().unwrap_or(""));
    let cap = qs_get(&params, "cap")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or_else(|| crate::config::env_i64("AMUX_NEEDSYOU_DIGEST_CAP", 20))
        .clamp(1, 500) as usize;
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => {
            return jresp(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": e.to_string()}),
            )
        }
    };
    let now = crate::config::now_f64();
    let (rows, total, asks) = match crate::db::board_store::needsyou_digest(&conn, now, usize::MAX) {
        Ok((mut v, total)) => {
            // Every ask as [card, asked_at], uncapped: the bell counts the ones
            // its owner has not cleared, which a capped list cannot say.
            let asks: Vec<Value> = v.iter().map(|r| json!([r.id, r.asked_at])).collect();
            v.truncate(cap);
            (v, total, asks)
        }
        Err(e) => {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            )
        }
    };
    // GROUPED FOR DISPLAY, ORDERED FOR TRIAGE. The underlying rows are already
    // oldest-first (recommendation c on the card: age is the ordering signal
    // that costs him, not today's newest asks) — grouping by lane afterward
    // must not silently re-sort within a lane, or the "oldest first" property
    // this endpoint exists to provide would be true of the flat list and false
    // of the thing a reader actually looks at.
    let mut by_lane: Vec<(String, Vec<Value>)> = Vec::new();
    for r in &rows {
        let entry = json!({
            "id": r.id,
            "title": r.title,
            "ask_question": r.ask_question,
            "ask_actor": r.ask_actor,
            "archived": r.archived,
            "age_days": (r.age_days * 10.0).round() / 10.0,
        });
        match by_lane.iter_mut().find(|(s, _)| s == &r.session) {
            Some((_, v)) => v.push(entry),
            None => by_lane.push((r.session.clone(), vec![entry])),
        }
    }
    j200(crate::api::measured::measured(
        json!({
            "cap": cap,
            "truncated": total > rows.len(),
            "shown": rows.len(),
            "asks": asks,
            "by_lane": by_lane.into_iter().map(|(s, cards)| json!({"session": s, "cards": cards})).collect::<Vec<_>>(),
            "note": "oldest needs:you ask fleet-wide first, per lane below it. `shown` can be \
                     less than `n_considered` when `truncated` is true -- that is the cap \
                     working, not the count being wrong (autofix.rs: a prior digest emitted 92 \
                     cards in one SMS). No delivery channel is wired to this endpoint; which one \
                     to use is the owner's call, still open on AF-510.",
        }),
        total,
    ))
}

/// GET /api/debug/duplicate-deliveries?since_h=24 — every lane that received
/// the SAME text twice inside the detector's window, newest first.
///
/// Reads `session_events` rows the detector writes, so it reports what actually
/// happened rather than re-deriving a heuristic. `window_ms` is echoed so a
/// reader knows what "duplicate" meant without going to the source.
///
/// `since_h` IS THE FLEET CONVENTION AND THIS ENDPOINT DID NOT SPEAK IT
/// (AF-482). Every other diagnostic takes `since_h` — /api/logs/analyze,
/// /api/logs/stats, /api/logs/writers, /api/debug/sse, the git-guard and
/// messages probes, and CLAUDE.md's observability table lists them that way.
/// This one took `hours` alone, and an unrecognised parameter fell back to the
/// 24h default silently.
///
/// Measured 2026-09-04, asking this endpoint for a month:
///     since_h=24 -> total 7      since_h=168 -> total 7
///     since_h=72 -> total 7      since_h=720 -> total 7
/// while 26 duplicate events existed. The number never moved because the
/// parameter was never read, and the payload said `measured: true` beside it.
/// This is the one endpoint a frustration sweep is told to consult for "was
/// that a double delivery", which is always a question about a SPECIFIC old
/// message, so a silently-24h window is wrong exactly when it is used.
///
/// Both names are accepted, `since_h` wins, and the response says WHICH ONE
/// answered. Echoing the resolved window is not enough on its own: `hours: 24`
/// in a reply to `since_h=720` is a true field that reads as agreement.
pub(super) async fn debug_duplicate_deliveries(
    State(state): State<AppState>,
    RawQuery(q): RawQuery,
) -> Response {
    let params = parse_qs(q.as_deref().unwrap_or(""));
    let (hours, window_param) = match (
        qs_get(&params, "since_h").and_then(|v| v.parse::<f64>().ok()),
        qs_get(&params, "hours").and_then(|v| v.parse::<f64>().ok()),
    ) {
        (Some(h), _) => (h, "since_h"),
        (None, Some(h)) => (h, "hours"),
        (None, None) => (24.0, "default"),
    };
    // Same bounds as `since_h_of` in request_log.rs, so the family agrees on
    // what an out-of-range window does instead of each probe choosing.
    let hours = hours.clamp(0.01, 24.0 * 365.0);
    let since = now_f64() - hours * 3600.0;
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => {
            return jresp(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": e.to_string()}),
            )
        }
    };
    let rows: Vec<Value> = conn
        .prepare(
            "SELECT ts, session, data FROM session_events \
             WHERE type='message.duplicate' AND ts > ?1 ORDER BY ts DESC LIMIT 200",
        )
        .and_then(|mut st| {
            let it = st.query_map(rusqlite::params![since], |r| {
                let data: Option<String> = r.get(2)?;
                Ok(json!({
                    "ts": r.get::<_, f64>(0)?,
                    "session": r.get::<_, String>(1)?,
                    "detail": data
                        .and_then(|d| serde_json::from_str::<Value>(&d).ok())
                        .unwrap_or(Value::Null),
                }))
            })?;
            Ok(it.flatten().collect())
        })
        .unwrap_or_default();
    let mut by_session: BTreeMap<String, i64> = BTreeMap::new();
    for r in &rows {
        *by_session
            .entry(r["session"].as_str().unwrap_or("").to_string())
            .or_insert(0) += 1;
    }

    // THE DENOMINATOR THIS PROBE NEVER HAD (AF-483).
    //
    // `total` counts what the detector ANNOUNCED. An unannounced duplicate is
    // therefore invisible to the only endpoint a sweep is told to consult, and
    // `total` is a lower bound with nothing beside it saying so. That is ethos
    // rule 4 one layer up from the probe: the measurement can read low for two
    // reasons and reports one number for both.
    //
    // The independent population is cmd_history itself: the same text to the
    // same lane inside the same window is a duplicate whether or not anything
    // noticed. Comparing the two is what turns "7 duplicates" into "7 announced
    // of 11 that happened", and it is the query that would have surfaced the
    // TOCTOU without a sweep — six pairs, two announced, measured by hand on
    // 2026-09-04.
    //
    // ts is MILLISECONDS here and `since` is SECONDS, which is the same split
    // the rest of this handler lives with; multiply rather than trusting the
    // column names to agree.
    let since_ms = (since * 1000.0) as i64;
    let pairs_in_history: Option<i64> = conn
        .query_row(
            "SELECT COUNT(*) FROM cmd_history a JOIN cmd_history b \
               ON b.session = a.session AND b.text = a.text AND b.id > a.id \
              AND b.ts - a.ts BETWEEN 0 AND ?2 \
             WHERE a.ts > ?1",
            rusqlite::params![since_ms, DUP_DELIVERY_WINDOW_MS],
            |r| r.get(0),
        )
        .ok();
    let unannounced = pairs_in_history.map(|p| (p - rows.len() as i64).max(0));
    // AF-320. `total: 0` reads as "no duplicates" whether the query ran or
    // silently returned nothing; `unwrap_or_default()` above makes that a real
    // path rather than a hypothetical one.
    j200(crate::api::measured::measured(
        json!({
        "hours": hours,
        // WHICH PARAMETER ANSWERED, because "hours: 24" alone cannot tell a
        // caller who asked for 720 that their parameter was never read. A
        // reader who typos `since_h` on any other probe would get 24h here and
        // no way to see it (AF-482).
        "window_param": window_param,
        "window_ms": DUP_DELIVERY_WINDOW_MS,
        "total": rows.len(),
        // ANNOUNCED vs HAPPENED. `total` is the first; these two are the second
        // and the difference. `null` when the comparison query itself failed,
        // which is distinct from 0 and must not read as "none missed".
        "pairs_in_history": pairs_in_history,
        "unannounced": unannounced,
        "by_session": by_session,
        "events": rows,
        "note": "a duplicate is the SAME text recorded twice for one lane inside window_ms. \
                 Deliveries are never suppressed on this signal — two identical sends can be \
                 deliberate, and dropping one would turn a visible annoyance into silent loss. \
                 `total` is what the detector ANNOUNCED; `pairs_in_history` is what cmd_history \
                 shows happened, counted independently. A non-zero `unannounced` means the \
                 detector missed some, so `total` alone is a lower bound (AF-483).",
        }),
        rows.len(),
    ))
}

pub(super) fn qs_first<'a>(qs: &'a [(String, String)], key: &str, default: &'a str) -> &'a str {
    qs_get(qs, key).unwrap_or(default)
}
pub(super) fn qs_flag(qs: &[(String, String)], key: &str) -> bool {
    matches!(qs_get(qs, key), Some("1") | Some("true") | Some("yes"))
}

// ---------------------------------------------------------------------------
// GET verbs (py:74887-75418).
// ---------------------------------------------------------------------------

pub(super) async fn get_dispatch(
    state: &AppState,
    name: &str,
    action: &str,
    subid: &str,
    qs: &[(String, String)],
) -> Response {
    match action {
        "send" if subid.is_empty() => {
            send_receipt_resolving(
                state,
                name,
                qs_first(qs, "msg_id", ""),
                qs_first(qs, "text", ""),
            )
            .await
        }
        "" => {
            // Bare GET → the SAME record the list endpoint serves (py:74892).
            match crate::api::sessions_legacy::legacy_sessions_values(state.store.clone()).await {
                Ok(arr) => match arr.into_iter().find(|x| x["name"] == json!(name)) {
                    Some(rec) => j200(rec),
                    None => jresp(
                        StatusCode::NOT_FOUND,
                        json!({"error": format!("session '{name}' not found")}),
                    ),
                },
                Err(e) => jresp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": e.to_string()}),
                ),
            }
        }
        "tasks" => j200(session_cc_tasks(name).await),
        // GET /api/sessions/<n>/subagents — this lane's forks/subagents, read
        // from their DURABLE transcripts rather than inferred from the pane
        // (AMUX-2635).
        //
        // The pane-glyph predicate this replaces matched 0 of 50 lanes, twice,
        // confirmed in both directions. The transcripts matched 50 of 50 — same
        // question, opposite answer, because the instrument was wrong and not
        // the feature. That is D1's documented exit: a real interface instead of
        // a scrape of rendered output, and it improves as Claude Code does
        // rather than breaking on the next glyph change.
        "subagents" => {
            let selected = match (qs_get(qs, "agent"), qs_get(qs, "conversation")) {
                (Some(agent), Some(conv)) => Some((agent, conv)),
                (None, None) => None,
                _ => {
                    return jresp(
                        StatusCode::BAD_REQUEST,
                        json!({"error":"agent and conversation are both required"}),
                    )
                }
            };
            let data = session_subagents(name, selected);
            if selected.is_some() && data.get("error").is_some() {
                jresp(StatusCode::NOT_FOUND, data)
            } else {
                j200(data)
            }
        }
        // Peek "Simple" tab (AMUX-3056): a plain-English summary of what this
        // worker just did, from its last assistant message via the shared
        // fastest/cheapest helper, cached per transcript+prompt. `?prompt=` is
        // the client-resolved standing prompt; `?refresh=1` forces regenerate.
        "simple" => {
            let prompt = qs_first(qs, "prompt", "");
            let generate = qs_flag(qs, "generate") || qs_flag(qs, "refresh");
            crate::api::simple::simple_response(
                name,
                if prompt.is_empty() {
                    None
                } else {
                    Some(prompt)
                },
                generate,
            )
            .await
        }
        "peek" => peek_verb(state, name, qs).await,
        "transcript" => {
            // Codex/Ollama run a native TUI whose raw mirror is what the owner saw
            // looked nothing like Claude (AMUX-3201). They also write a
            // structured rollout to disk, so return that as the uniform
            // TranscriptEvent model and let the client render it Claude-like;
            // Claude keeps its ANSI `output`. A worker whose rollout can't be
            // resolved falls through to ANSI (empty for non-Claude), so the tab
            // degrades to a message rather than a wrong transcript.
            let provider = provider_of(&parse_env(name));
            if matches!(provider.as_str(), "codex" | "ollama") {
                let evs = codex_transcript_events(name, 400).unwrap_or_default();
                let empty = evs.is_empty();
                return j200(json!({
                    "name": name,
                    "provider": provider,
                    "events": evs,
                    "empty": empty,
                    "source": "codex-rollout",
                }));
            }
            let mx: usize = qs_first(qs, "max", "40000").parse().unwrap_or(40000);
            let txt = render_session_transcript(name, mx);
            if txt.is_empty() {
                j200(json!({"name": name, "provider": provider, "output": "", "empty": true}))
            } else {
                j200(
                    json!({"name": name, "provider": provider, "output": txt, "source": "transcript"}),
                )
            }
        }
        // The worker's most recent full assistant message, clean — what the
        // "read latest message" ellipsis action speaks (AMUX-3021).
        "last-message" => {
            let mx: usize = qs_first(qs, "max", "8000").parse().unwrap_or(8000);
            let (txt, at) = last_assistant_message_at(name, mx);
            j200(json!({
                "name": name,
                "text": txt,
                "at": at,
                "chars": txt.chars().count(),
                "empty": txt.is_empty(),
            }))
        }
        "status-explain" => {
            // AMUX-3434: the status derivation's WHY — which rule decided,
            // over what evidence, inside which trust window — from the SAME
            // snapshot and the same code path the session list uses
            // (derive_status_explain IS the derivation; the list discards the
            // explanation). When a badge is wrong, this is one GET instead of
            // a screenshot investigation (AMUX-3426; ethos rule 4).
            //
            // `running` must go through `worker_running` (ACW-6), not
            // `agent_running` directly: this comment claimed "the SAME code
            // path the session list uses" while computing `running` from the
            // tmux pane alone, which a chat worker never has. Measured live
            // 2026-09-26: `amux-chatbot` mid-turn (`/chat` reported
            // `busy: true`) explained itself here as `decided_by:
            // "not_running"`, while the session list — which already used
            // the type-aware adapter — correctly showed `running: true`. Two
            // answers to "is this worker running" is the exact drift this
            // endpoint exists to make visible, not commit.
            let store = state.store.clone();
            let nm = name.to_string();
            let joined = crate::db::interactions::spawn_blocking(move || -> anyhow::Result<_> {
                let conn = store.read()?;
                let mut fs = crate::api::sessions_legacy::FleetSignals::load(&conn);
                fs.capture_panes();
                let running = fs.worker_running(&nm);
                let (status, explain) = fs.derive_status_explain(&nm, running);
                // THE RETROSPECTIVE HALF (AMUX-3761). Everything above answers
                // "why is this lane's badge what it is RIGHT NOW", and every
                // question anyone actually asks about a badge is about a moment
                // that has already passed — a screenshot arrives minutes late,
                // by which time the lane has taken another turn and the live
                // verdict is a different, correct, useless answer.
                let (history, since) = status_decision_history(&conn, &nm, 20);
                let native_events = super::super::native_status::history(&conn, &nm);
                Ok((running, status, explain, history, since, native_events))
            })
            .await;
            match joined {
                Ok(Ok((running, status, explain, history, since, native_events))) => j200(json!({
                    "session": name,
                    "running": running,
                    "status": status,
                    "explain": explain,
                    "history": history,
                    "native_events": native_events,
                    // AN EMPTY HISTORY HAS TWO MEANINGS and they are opposite:
                    // this lane has been stable, or nothing has been sampling
                    // it. `history_recorded_since` is null in the second case,
                    // and the cadence says how coarse the sample is, because a
                    // flip that completes inside one tick leaves no row and
                    // that gap must not read as "it never changed".
                    "history_recorded_since": since,
                    "history_sample_secs": crate::runtime_jobs::status_history::tick_secs(),
                    "note": "decided_by names the rule that produced `status`; transition/pane/report carry the evidence and trust windows the rules weighed. Fresh snapshot, same derivation the session list uses. `history` is a SAMPLE on change at `history_sample_secs`, not a log of every derivation.",
                })),
                Ok(Err(e)) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": e.to_string()})),
                )
                    .into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": e.to_string()})),
                )
                    .into_response(),
            }
        }
        "info" => {
            // py:20461 get_session_info.
            let cfg = parse_env(name);
            let raw_dir = cfg.get_or("CC_DIR", "");
            let dir = if raw_dir.is_empty() {
                String::new()
            } else {
                work_dir_of(&cfg)
            };
            j200(json!({
                "name": name,
                "dir": dir,
                "desc": cfg.get_or("CC_DESC", ""),
                "pinned": cfg.get("CC_PINNED") == Some("1"),
                "tags": cfg.get_or("CC_TAGS", "").split(',').map(str::trim).filter(|t| !t.is_empty()).collect::<Vec<_>>(),
                "tag_expires": crate::runtime_jobs::group_expiry::parse(cfg.get_or(crate::runtime_jobs::group_expiry::KEY, "")),
                "flags": cfg.get_or("CC_FLAGS", ""),
                "provider": cfg.get_or("CC_PROVIDER", "claude"),
                "running": is_running(name).await,
                "raw": std::fs::read_to_string(env_path(name)).unwrap_or_default(),
            }))
        }
        "instructions" => instructions_get_verb(name),
        "dirty" => dirty_verb(name).await,
        "commit-guard" => commit_guard_verb(name),
        "meta" => {
            // py:75162 — merged meta + env-derived fields.
            let cfg = parse_env(name);
            let meta = load_meta(name);
            let provider = provider_of(&cfg);
            let flags = cfg.get_or("CC_FLAGS", "");
            let env_mtime = env_path(name)
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let mf = mem_file(name);
            let mem_size = mf.metadata().map(|m| m.len()).unwrap_or(0);
            let mut out = meta.clone();
            if !out.contains_key("creator") {
                out.insert("creator".into(), json!(cfg.get_or("CC_CREATOR", "")));
            }
            let made = super::super::attribution::made_by(meta.get("created_by").unwrap_or(&Value::Null), cfg.get_or("CC_CREATOR", ""), cfg.get_or("CC_SPAWNED_BY", ""));
            out.insert("created_by".into(), made);
            let configured = configured_model_for(
                &provider,
                cfg.get_or("CC_MODEL", ""),
                cfg.get_or("CC_FLAGS", ""),
            );
            out.insert("name".into(), json!(name));
            out.insert("dir".into(), json!(cfg.get_or("CC_DIR", "")));
            out.insert("provider".into(), json!(provider));
            out.insert("flags".into(), json!(flags));
            out.insert("configured_model".into(), json!(configured));
            out.insert("desc".into(), json!(cfg.get_or("CC_DESC", "")));
            out.insert(
                "tags".into(),
                json!(cfg
                    .get_or("CC_TAGS", "")
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()),
            );
            out.insert("env_updated".into(), json!(env_mtime));
            out.insert("mem_size".into(), json!(mem_size));
            out.insert("mem_path".into(), json!(mf.to_string_lossy()));
            j200(Value::Object(out))
        }
        "log" => log_get(name, subid, qs),
        "transcripts" => {
            if !subid.is_empty() {
                // Download one backup file.
                let tf = transcripts_dir().join(name).join(subid);
                if !tf.is_file() {
                    return not_found();
                }
                let Ok(data) = std::fs::read(&tf) else {
                    return not_found();
                };
                return (
                    StatusCode::OK,
                    [
                        ("content-type", "application/x-ndjson".to_string()),
                        (
                            "content-disposition",
                            format!("attachment; filename=\"{subid}\""),
                        ),
                    ],
                    data,
                )
                    .into_response();
            }
            j200(json!({"transcripts": list_session_transcripts(name)}))
        }
        "tracked-files" => tracked_files_verb(name),
        "worktree" => worktree_get_verb(name, subid).await,
        "stats" => {
            let cfg = parse_env(name);
            j200(get_claude_stats(cfg.get_or("CC_DIR", "")))
        }
        "git" => git_get(name, subid, qs).await,
        "memory" => memory_get_verb(name),
        "memory-inherited" => {
            let wd = session_work_dir(name);
            let names: Vec<String> = qs_first(qs, "file", "")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let effective = if names.is_empty() {
                mem_inherit_files()
            } else {
                names.clone()
            };
            let inh = inherited_instruction_files(&wd, &effective);
            let found: Vec<&Value> = inh.iter().filter(|l| l["exists"] == json!(true)).collect();
            let missing: Vec<Value> = inh
                .iter()
                .filter(|l| l["exists"] != json!(true))
                .map(|l| {
                    let mut m = l.as_object().cloned().unwrap_or_default();
                    m.remove("text");
                    Value::Object(m)
                })
                .collect();
            let total: u64 = found.iter().map(|l| l["bytes"].as_u64().unwrap_or(0)).sum();
            j200(json!({
                "worker": name,
                "dir": wd,
                "filenames": effective,
                "configured_by": "AMUX_MEMORY_INHERIT_FILES (server.env), or ?file= on this call",
                "note": "Loaded by Claude Code itself, not composed by amux — shown so the inheritance is visible, not duplicated into memory.",
                "found": found,
                "missing": missing,
                "total_bytes": total,
            }))
        }
        "search" => {
            let q = qs_first(qs, "q", "").trim().to_string();
            let lim_raw = qs_first(qs, "limit", "").trim().to_string();
            let lim: i64 = if lim_raw.is_empty() {
                0
            } else {
                lim_raw
                    .parse::<i64>()
                    .map(|v| v.clamp(1, 2000))
                    .unwrap_or(0)
            };
            let root = session_work_dir(name);
            if root.is_empty() {
                return j200(json!({
                    "session": name, "query": q, "root": "", "engine": "", "results": [],
                    "files": 0, "matches": 0, "truncated": false,
                    "searched_ignored": qs_flag(qs, "ignored"),
                    "searched_hidden": qs_flag(qs, "ignored"),
                    "limit": if lim != 0 { lim } else { 300 },
                    "error": "worker has no CC_DIR configured",
                }));
            }
            let literal = !matches!(
                qs_get(qs, "literal"),
                Some("0") | Some("false") | Some("no")
            );
            let case = qs_first(qs, "case", "smart").to_lowercase();
            let globs: Vec<String> = qs
                .iter()
                .filter(|(k, v)| k == "glob" && !v.is_empty())
                .map(|(_, v)| v.clone())
                .collect();
            let mut out = crate::api::fs::fs_search(
                &root,
                &q,
                lim,
                literal,
                &case,
                qs_flag(qs, "ignored"),
                &globs,
            )
            .await;
            out.insert("session".into(), json!(name));
            let status = if out.get("error").and_then(|e| e.as_str()) == Some("missing query") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            };
            jresp(status, Value::Object(out))
        }
        "steer" => steer_history_verb(state, name, qs).await,
        "env-explain" => env_explain_verb(name, qs),
        // STILL 501, and now for a REASON rather than a port gap. `memory` and
        // `rules` are advertised at [global, group, worker] and the scope UI
        // writes all three, but `write_claude_memory` composes only global +
        // worker: `memory/tags/<group>.md` is written by scope and read by
        // nothing (AF-296). An explain built today would have to report that
        // one of the three advertised levels is inert, which is a defect
        // report, not an explanation. Fix the composition, then explain what
        // actually happens.
        "memory-explain" => jresp(
            StatusCode::NOT_IMPLEMENTED,
            json!({
                "error": "memory-explain is not implemented",
                "why": "the composition it would explain is itself incomplete: group-level \
                        memory is written by /api/scope and read by no consumer (AF-296)",
                "meanwhile": format!("GET /api/sessions/{name}/memory-inherited shows the \
                                      CLAUDE.md inheritance, which is a DIFFERENT layering \
                                      (loaded by Claude Code, not composed by amux)"),
                "card": "AF-296",
            }),
        ),
        _ => not_found(),
    }
}

/// GET log?at_line=N: the lines around line N of the terminal log, so a search
/// hit ("mixpeek-general.log:337458") opens where it was found. Search counts
/// 1-based lines split on '\n' over the raw bytes (log_search.rs, the search
/// index), so this splits the same bytes the same way and never collapses
/// blank runs: line N here is line N there. `rotated=1` reads `<name>.log.1`.
pub(super) fn log_window(name: &str, at: &str, qs: &[(String, String)]) -> Response {
    let Ok(at) = at.parse::<usize>() else {
        return jresp(StatusCode::BAD_REQUEST, json!({"error": "at_line must be a line number"}));
    };
    let rotated = qs_flag(qs, "rotated");
    let path = if rotated { rotated_log_path(name) } else { log_path(name) };
    let Ok(data) = std::fs::read(&path) else {
        return jresp(StatusCode::NOT_FOUND, json!({"error": "no log", "rotated": rotated}));
    };
    let before: usize = qs_first(qs, "before", "120").parse().unwrap_or(120).min(2000);
    let after: usize = qs_first(qs, "after", "120").parse().unwrap_or(120).min(2000);
    let mut lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    if data.ends_with(b"\n") {
        lines.pop();
    }
    let total = lines.len();
    if at == 0 || at > total {
        tracing::warn!(session = name, at_line = at, total, rotated, "verdict=log_window_out_of_range");
        return jresp(
            StatusCode::NOT_FOUND,
            json!({"error": "line is past the end of the log (it may have rotated)", "at_line": at, "total": total, "rotated": rotated}),
        );
    }
    let first = at.saturating_sub(before).max(1);
    let last = (at + after).min(total);
    let text: Vec<String> = lines[first - 1..last]
        .iter()
        .map(|l| strip_ansi(&String::from_utf8_lossy(l)).trim_end_matches('\r').to_string())
        .collect();
    j200(json!({
        "session": name, "rotated": rotated, "at_line": at,
        "first": first, "last": last, "total": total, "lines": text,
    }))
}

pub(super) fn log_get(name: &str, subid: &str, qs: &[(String, String)]) -> Response {
    // Conversation readers need complete records, not terminal paint deltas.
    // Raw downloads keep their existing contract.
    if subid.is_empty() && qs_first(qs, "source", "") == "conversation" {
        return transcript_history::response(name, qs);
    }
    let lp = log_path(name);
    let want_plain = matches!(
        qs_first(qs, "plain", "0").to_lowercase().as_str(),
        "1" | "true" | "yes"
    );
    if subid == "info" {
        if want_plain {
            return match write_plain_log(name) {
                None => j200(
                    json!({"exists": false, "size": 0, "path": plain_log_path(name).to_string_lossy(), "plain": true}),
                ),
                Some((cp, size)) => {
                    let mtime = cp
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    j200(
                        json!({"exists": true, "size": size, "mtime": mtime, "path": cp.to_string_lossy(), "plain": true}),
                    )
                }
            };
        }
        let Ok(md) = lp.metadata() else {
            return j200(json!({"exists": false, "size": 0, "path": lp.to_string_lossy()}));
        };
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // Rotation is only honest if the reader is TOLD an older generation
        // exists — otherwise `size` reads as "everything this session ever
        // produced" and a roll looks like the log was cleared.
        let rp = rotated_log_path(name);
        let rotated = rp.metadata().map(|m| m.len()).ok();
        return j200(json!({
            "exists": true, "size": md.len(), "mtime": mtime, "path": lp.to_string_lossy(),
            "rotated": rotated.is_some(),
            "rotated_size": rotated.unwrap_or(0),
            "rotated_path": rotated.map(|_| rp.to_string_lossy().into_owned()),
            "rotate_max_bytes": log_rotate_bytes(),
        }));
    }
    if !subid.is_empty() {
        return not_found();
    }
    if let Some(at) = qs_get(qs, "at_line") {
        return log_window(name, at, qs);
    }
    let Ok(mut data) = std::fs::read(&lp) else {
        return jresp(StatusCode::NOT_FOUND, json!({"error": "no log"}));
    };
    let tail_kb: usize = qs_first(qs, "tail_kb", "0")
        .parse::<usize>()
        .unwrap_or(0)
        .min(1024);
    let before_kb: usize = qs_first(qs, "before_kb", "0").parse::<usize>().unwrap_or(0);
    if before_kb > 0 {
        let keep = data.len().saturating_sub(before_kb * 1024);
        data.truncate(keep);
    }
    let pre_len = data.len();
    if tail_kb > 0 && data.len() > tail_kb * 1024 {
        data = data[data.len() - tail_kb * 1024..].to_vec();
        if let Some(nl) = data.iter().position(|b| *b == b'\n') {
            if nl < 4096 {
                data = data[nl + 1..].to_vec();
            }
        }
    }
    let remaining = pre_len - data.len();
    if want_plain {
        let text = collapse_blank_runs(&strip_ansi(&String::from_utf8_lossy(&data)));
        data = text.into_bytes();
    }
    // Two INDEPENDENT ways this body is not the whole log, and a caller that
    // sees only `x-log-remaining` cannot tell them apart: the tail_kb slice
    // (bytes dropped from this file) and rotation (a whole prior generation
    // sitting in <name>.log.1). Report both, and a single boolean the caller
    // can branch on without arithmetic.
    let rotated_bytes = rotated_log_path(name)
        .metadata()
        .map(|m| m.len())
        .unwrap_or(0);
    (
        StatusCode::OK,
        [
            ("content-type", "text/plain; charset=utf-8".to_string()),
            (
                "content-disposition",
                format!("attachment; filename=\"{name}.log\""),
            ),
            // The dashboard can have an older worker's log request in flight
            // while a reconnect restores or opens a different worker.  Carry
            // the resolved identity with the bytes so the client can refuse a
            // cross-worker response rather than trusting its mutable UI state.
            ("x-amux-session", name.to_string()),
            ("x-log-remaining", remaining.to_string()),
            ("x-log-rotated-bytes", rotated_bytes.to_string()),
            (
                "x-log-truncated",
                if remaining > 0 || rotated_bytes > 0 {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
        ],
        data,
    )
        .into_response()
}

/// The worker's own worktree, where start_session puts it; None without one.
pub(crate) fn worker_worktree(name: &str) -> Option<PathBuf> {
    let path = crate::fanout_workspace::load(&home(), name)
        .map(|w| PathBuf::from(w.path))
        .unwrap_or_else(|| {
            let cfg = parse_env(name);
            Path::new(cfg.get_or("CC_DIR", "")).join(".worktrees").join(name)
        });
    path.join(".git").exists().then_some(path)
}

/// GET /api/sessions/<n>/worktree: the worktree's profile, the folders it
/// checks out and its size on disk (AMUX-5341). `/profiles` lists the
/// profiles the worker's repo offers, from its scripts/worktree.sh.
pub(super) async fn worktree_get_verb(name: &str, subid: &str) -> Response {
    let cfg = parse_env(name);
    let profile = cfg.get_or("CC_WORKTREE_PROFILE", "").to_string();
    if subid == "profiles" {
        let dir = cfg.get_or("CC_DIR", "").to_string();
        let repo = repo_toplevel(&dir).await.unwrap_or(dir);
        let mut v = super::super::worktree_profiles::listing(&repo).await;
        v["current"] = json!(profile);
        return j200(v);
    }
    let Some(path) = worker_worktree(name) else {
        return j200(json!({"measured": true, "n_considered": 0, "worktree": false, "profile": profile}));
    };
    let p = path.to_string_lossy().into_owned();
    // `sparse-checkout list` fails on a non-sparse worktree: that is a full one.
    let sparse = run_cmd("git", &["-C", &p, "sparse-checkout", "list"], OP_TIMEOUT).await;
    let folders: Vec<String> = sparse
        .as_ref()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
        .unwrap_or_default();
    let du = run_cmd("du", &["-sk", &p], OP_TIMEOUT * 6).await;
    let size_kb = du
        .as_ref()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().next()?.parse::<u64>().ok());
    j200(json!({
        "measured": size_kb.is_some(), "n_considered": 1, "worktree": true, "path": p,
        "profile": profile, "full": folders.is_empty(), "folders": folders,
        "size_kb": size_kb,
        "why_unmeasured": if size_kb.is_none() { json!("du did not finish") } else { Value::Null },
    }))
}

/// POST /api/sessions/<n>/worktree {"widen": ["studio", "gtm/data"]}: add
/// profiles or folders to the worker's sparse worktree through the repo's
/// scripts/worktree.sh (`full` makes it a full checkout).
pub(super) async fn worktree_widen_verb(name: &str, body: &Value) -> Response {
    let add: Vec<String> = match body.get("widen") {
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_string()).collect(),
        Some(Value::String(s)) => s.split([',', ' ']).map(|x| x.trim().to_string()).collect(),
        _ => vec![],
    };
    let add: Vec<String> = add.into_iter().filter(|s| !s.is_empty()).collect();
    // A profile name or a repo-relative folder; nothing that could leave the tree.
    let ok = |t: &str| {
        !t.starts_with('/') && !t.starts_with('-') && !t.split('/').any(|seg| seg == "..")
            && t.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
    };
    if add.is_empty() || !add.iter().all(|t| ok(t)) {
        return jresp(StatusCode::BAD_REQUEST, json!({"error":
            "widen needs profile names or repo-relative folders, e.g. {\"widen\": [\"studio\"]}"}));
    }
    let Some(path) = worker_worktree(name) else {
        return jresp(StatusCode::CONFLICT, json!({"error": format!("{name} has no worktree")}));
    };
    let p = path.to_string_lossy().into_owned();
    let repo = repo_toplevel(&p).await.unwrap_or_default();
    let Some(script) = worktree_script_at(&p, "HEAD").await else {
        return jresp(StatusCode::CONFLICT, json!({"error": format!("this repo has no {WORKTREE_SCRIPT}")}));
    };
    let mut args = vec!["widen", p.as_str()];
    args.extend(add.iter().map(String::as_str));
    let out = run_worktree_script(&script, &repo, &args, WORKTREE_ADD_TIMEOUT).await;
    let ok = out.as_ref().is_some_and(|o| o.status.success());
    let text = |f: fn(&std::process::Output) -> &Vec<u8>| {
        out.as_ref().map(|o| String::from_utf8_lossy(f(o)).trim().to_string()).unwrap_or_default()
    };
    let (stdout, stderr) = (text(|o| &o.stdout), text(|o| &o.stderr));
    if ok {
        // THE SCRIPT'S EXIT 0 IS NOT THE CHECK (2026-09-30). All seven gs12
        // worktrees reported "now checks out: ... research/goal-specs" while the
        // directory stayed absent; a `git sparse-checkout reapply` materialised
        // it. So every requested FOLDER that exists at HEAD must be on disk
        // before this says ok: reapply once if not, and name what is still
        // missing. Profile names are expanded by the script and are not paths.
        let missing_now = |root: &std::path::Path, list: &[String]| -> Vec<String> {
            list.iter().filter(|t| !root.join(t).exists()).cloned().collect()
        };
        let mut folders = Vec::new();
        for t in &add {
            let spec = format!("HEAD:{t}");
            if git_out(&p, &["cat-file", "-e", &spec], Duration::from_secs(10)).await.is_some() {
                folders.push(t.clone());
            }
        }
        let mut missing = missing_now(&path, &folders);
        let reapplied = !missing.is_empty();
        if reapplied {
            let _ = git_out(&p, &["sparse-checkout", "reapply"], Duration::from_secs(120)).await;
            missing = missing_now(&path, &folders);
        }
        if !missing.is_empty() {
            tracing::warn!(session = name, widen = ?add, missing = ?missing, measured = true,
                n_considered = folders.len(), verdict = "worktree_widen_unmaterialized",
                "widen reported success but these folders are not on disk, even after a reapply");
            return jresp(StatusCode::UNPROCESSABLE_ENTITY, json!({"ok": false,
                "error": format!("widen updated the sparse list but {} did not appear on disk", missing.join(", ")),
                "missing": missing, "output": stdout}));
        }
        tracing::info!(session = name, widen = ?add, reapplied, measured = true, n_considered = folders.len().max(1),
            verdict = if reapplied { "worktree_widened_after_reapply" } else { "worktree_widened" },
            "worktree widened through scripts/worktree.sh; requested folders verified on disk");
        j200(json!({"ok": true, "output": stdout, "verified": folders, "reapplied": reapplied}))
    } else {
        tracing::warn!(session = name, widen = ?add, detail = %stderr, measured = true,
            n_considered = 1, verdict = "worktree_widen_failed", "scripts/worktree.sh widen failed");
        jresp(StatusCode::UNPROCESSABLE_ENTITY, json!({"ok": false, "error": if stderr.is_empty() { "widen timed out".to_string() } else { stderr }}))
    }
}

/// GET git (+ commits / commit-detail / diff), py:75277-75361. The
/// _install_amux_commit_hook side effect is not ported (Python still owns
/// hook installation during coexistence).
pub(crate) async fn git_get(name: &str, subid: &str, qs: &[(String, String)]) -> Response {
    let wd = session_work_dir(name);
    match subid {
        "commits" => {
            let count: i64 = qs_first(qs, "count", "30").parse().unwrap_or(30);
            let fmt = "%H%x00%an%x00%ai%x00%s%x00%b%x1E";
            let count_arg = format!("-{count}");
            let fmt_arg = format!("--format={fmt}");
            let mut commits = vec![];
            if let Some(out) =
                git_out(&wd, &["log", &count_arg, &fmt_arg], Duration::from_secs(10)).await
            {
                let sess_re = cached_re!(r"(?m)^Amux-Session:\s*(.+)$");
                for entry in out.split('\u{1E}') {
                    let entry = entry.trim();
                    if entry.is_empty() {
                        continue;
                    }
                    let parts: Vec<&str> = entry.splitn(5, '\0').collect();
                    if parts.len() >= 4 {
                        let mut body_txt = parts
                            .get(4)
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        let mut amux_sess = String::new();
                        if let Some(m) = sess_re.captures(&body_txt) {
                            amux_sess = m[1].trim().to_string();
                            body_txt = sess_re.replace_all(&body_txt, "").trim().to_string();
                        }
                        commits.push(json!({
                            "hash": parts[0], "author": parts[1], "date": parts[2],
                            "subject": parts[3], "body": body_txt, "amux_session": amux_sess,
                        }));
                    }
                }
            }
            j200(json!({"commits": commits}))
        }
        "commit-detail" => {
            let sha = qs_first(qs, "sha", "").to_string();
            if sha.is_empty() {
                return jresp(StatusCode::BAD_REQUEST, json!({"error": "sha required"}));
            }
            // Commit-ish only — prevents `--output=<path>` arbitrary writes.
            let ok_re =
                regex::Regex::new(r"^(?:[0-9a-fA-F]{4,64}|[A-Za-z0-9][A-Za-z0-9._/\-]{0,120})$")
                    .unwrap();
            if !ok_re.is_match(&sha) {
                return jresp(StatusCode::BAD_REQUEST, json!({"error": "invalid sha"}));
            }
            let show = git_out(
                &wd,
                &["show", &sha, "--stat", "--format=%H%n%an%n%ai%n%s%n%b%x00"],
                Duration::from_secs(10),
            )
            .await
            .unwrap_or_default();
            let parts: Vec<&str> = show.splitn(2, '\0').collect();
            let meta: Vec<&str> = parts
                .first()
                .map(|p| p.splitn(5, '\n').collect())
                .unwrap_or_default();
            let stat = parts
                .get(1)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let diff = git_out(&wd, &["show", &sha, "--format="], Duration::from_secs(10))
                .await
                .unwrap_or_default();
            j200(json!({
                "hash": meta.first().copied().unwrap_or(sha.as_str()),
                "author": meta.get(1).copied().unwrap_or(""),
                "date": meta.get(2).copied().unwrap_or(""),
                "subject": meta.get(3).copied().unwrap_or(""),
                "body": meta.get(4).map(|s| s.trim()).unwrap_or(""),
                "stat": stat,
                "diff": diff,
            }))
        }
        "diff" => {
            let file_path = qs_first(qs, "file", "").to_string();
            let staged = qs_first(qs, "staged", "0") == "1";
            let base = qs_first(qs, "base", "").to_string();
            if !base.is_empty() {
                let base_re = cached_re!(r"^[A-Za-z0-9][A-Za-z0-9._/\-]{0,120}$");
                if !base_re.is_match(&base) {
                    return jresp(StatusCode::BAD_REQUEST, json!({"error": "invalid base"}));
                }
            }
            let mut args: Vec<String> = vec!["diff".into()];
            if !base.is_empty() {
                args.push(format!("{base}..HEAD"));
            } else if staged {
                args.push("--cached".into());
            }
            if !file_path.is_empty() {
                args.push("--".into());
                args.push(file_path.clone());
            }
            let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
            let diff = git_out(&wd, &args_ref, Duration::from_secs(10))
                .await
                .unwrap_or_default();
            j200(json!({"diff": diff, "file": file_path}))
        }
        "" => {
            let detail = qs_first(qs, "detail", "0") == "1";
            let cfg = parse_env(name);
            let mut info = git_info(&wd, detail).await;
            if detail {
                let sb = cfg.get_or("CC_BRANCH", "");
                info["session_branch"] = json!(if sb == "none" { "" } else { sb });
            }
            j200(info)
        }
        _ => not_found(),
    }
}

// ---------------------------------------------------------------------------
// tracked-files POST/DELETE (py:75419) — includes the conversation-id
// adoption guard (cross-link refusal).
// ---------------------------------------------------------------------------

pub(super) fn conversation_owned_by_other(conv_id: &str, this_session: &str) -> String {
    if conv_id.is_empty() {
        return String::new();
    }
    if let Ok(rd) = std::fs::read_dir(sessions_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(other) = fname.strip_suffix(".meta.json") else {
                continue;
            };
            if other == this_session {
                continue;
            }
            if meta_str(&load_meta(other), "cc_conversation_id") == conv_id {
                return other.to_string();
            }
        }
    }
    String::new()
}

/// Outcome of a lane telling us its own conversation id. Named rather than a
/// bool because the three cases carry different information and exactly one of
/// them is an incident (`Conflict`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConvAdopt {
    /// Nothing usable in the report, or it already matches — no write.
    Unchanged,
    /// Stamped. Carries the previous value ("" when the lane had none), because
    /// "was blind, now visible" and "moved to a new conversation" are different
    /// events and only the first closes an absorption window.
    Adopted { was: String },
    /// Another lane's meta claims this id. REFUSED — see the comment below.
    Conflict { owner: String },
}

impl ConvAdopt {
    /// Rendered into the `/report` response body, not merely logged.
    ///
    /// Because a caller must be able to CONFIRM AT THE FIELD. The hook that
    /// feeds this fires unattended thousands of times a day; if adoption
    /// silently stops working — a payload key renamed upstream, a conflict that
    /// never clears — a 200 with `{"ok":true}` looks exactly like success. That
    /// is the failure this repo paid for twice on 2026-08-07 (a PATCH whose
    /// `ignored_fields` nobody read), and a self-healing mechanism is precisely
    /// the kind nobody watches once it appears to work.
    pub(super) fn as_json(&self) -> Value {
        match self {
            ConvAdopt::Unchanged => json!({"adopted": false}),
            ConvAdopt::Adopted { was } => json!({
                "adopted": true,
                "previous": was,
                "healed_blind_lane": was.is_empty(),
            }),
            ConvAdopt::Conflict { owner } => json!({
                "adopted": false,
                "conflict_with": owner,
                "error": format!(
                    "another lane ('{owner}') already claims this conversation id; refusing to \
                     cross-link — this lane stays unresolvable to the staged guard until fixed"
                ),
            }),
        }
    }
}

/// Adopt a conversation id a lane REPORTED ABOUT ITSELF (Stop / UserPromptSubmit
/// hook payload -> `POST /api/sessions/<n>/report`).
///
/// WHY THIS EXISTS (AMUX-2936's resume trigger, fired 2026-08-15). The staged
/// guard calls a cotenant BLIND when it cannot resolve that lane's transcript,
/// and blind is the one class through which a work-absorbing commit passes
/// silently: `foreign` exits 1 and blocks, but an invisible lane cannot produce
/// a `foreign` row at all, so its files land in `unclaimed`.
///
/// Measured over 8h51m on 2026-08-15: 321 blind-cotenant warnings on
/// /Users/owner/Dev/mixpeek, from 29 distinct committing lanes, and 304 of them
/// name ONE lane — `mixpeek-general`, which is RUNNING. Its meta has
/// `cc_conversation_id: ""`, so `session_jsonl_path` falls through to the title
/// match and the single-unclaimed fallback, finds 4 unclaimed transcripts in a
/// shared project dir, and CORRECTLY refuses to guess. The refusal is right; the
/// guessing is what should not have been necessary.
///
/// And it was not necessary: Claude Code hands every hook a payload containing
/// `session_id` and `transcript_path`. amux was discarding it — the Stop hook
/// posted a literal `{"state":"idle","source":"stop-hook"}` and read nothing
/// from stdin — and then spending a 162-file scan downstream trying to
/// re-derive precisely that id. The harness knows its own conversation; ask it
/// (ethos D1) instead of inferring from a shared directory's mtimes.
///
/// WHY NOT the newest jsonl in the project dir (the tempting fix, and the reason
/// this is a function with a refusal in it rather than an `update_meta` call): ~/Dev/mixpeek hosts about thirty
/// lanes. On 2026-08-09 it stamped the `amux` lane with `amux-rust`'s LIVE
/// conversation during a model swap and the next start resumed a copy of
/// another lane's brain. Adopting a neighbour's transcript is strictly worse
/// than staying blind: blind under-reports, cross-linked MIS-reports, and the
/// guard would then confidently attribute a peer's edits to the wrong lane.
///
/// So the cross-link refusal is kept, and it is LOUD. A reported id that another
/// lane's meta already claims is the one shape that cannot be a benign restart,
/// and silently dropping it would leave the lane blind with no trace of why.
/// How long a conversation claim survives without its OWNER re-confirming it.
///
/// A live lane's hooks report their conversation id every few seconds, so this
/// window is hundreds of missed reports, not a couple.
pub(super) fn conv_claim_stale_s() -> i64 {
    crate::environment::process("AMUX_CONV_CLAIM_STALE_S")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(1800)
}

/// What to do about a claim another lane holds on the id we were just handed.
///
/// PURE ON PURPOSE (AMUX-3897). The effectful version reads and writes meta
/// files under the real `~/.amux`, and the property under test is the DECISION.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConvClaim {
    /// The owner confirmed recently. Their claim stands; stay blind.
    Refuse,
    /// The claim predates confirmation tracking, so its age is unknown. Start
    /// the clock and refuse THIS time. A live owner re-confirms within seconds
    /// and never ages out; a dead one ages out exactly once.
    StampAndRefuse,
    /// The owner has not re-confirmed for a full window. Take it.
    Takeover,
}

/// `confirmed_at` is the last time the OWNER itself reported this id.
///
/// AMUX-3897. The refusal this gates is correct and had no expiry: a lane that
/// restarts onto a different conversation keeps holding the old id, and the
/// lane actually running that conversation can never take it. Measured live on
/// 2026-08-30: `desktop` went idle on 08-28 still holding
/// 15819f9b-aaf6-46fb-889d-175a8e134a4d, and `ts-gke` — whose hooks report that
/// id every ~5s because it is genuinely ts-gke's conversation — was refused 205
/// times and stayed blind to the staged guard throughout.
///
/// The card proposed keying staleness on "the claimant STARTED after the claim
/// was stamped", and correctly declined to ship it: a RESUMED lane keeps its id
/// across a restart, so that test cannot tell an abandoned claim from a resumed
/// one, and two live lanes could ping-pong an id against a mechanism whose own
/// doc says cross-linking is worse than blindness.
///
/// Confirmation time does not have that failure. A resumed lane reports the id
/// it still holds, which refreshes the stamp, so it never goes stale and the
/// ping-pong cannot start. Only a lane that has STOPPED reporting an id ages
/// out of it, which is the actual condition being detected.
pub(crate) fn conv_claim_verdict(confirmed_at: i64, now: i64, window_s: i64) -> ConvClaim {
    if confirmed_at <= 0 {
        return ConvClaim::StampAndRefuse;
    }
    if now - confirmed_at >= window_s {
        return ConvClaim::Takeover;
    }
    ConvClaim::Refuse
}

pub(crate) fn adopt_reported_conv_id(name: &str, reported: &str) -> ConvAdopt {
    let reported = reported.trim();
    // A transcript stem is a UUID. Anything else is a caller mistake, not an id;
    // refusing early keeps a typo out of meta where it would resolve to nothing
    // and look exactly like the blindness this is meant to end.
    let plausible = reported.len() >= 32
        && reported.len() <= 64
        && reported.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if !plausible {
        return ConvAdopt::Unchanged;
    }
    let meta = load_meta(name);
    let was = meta_str(&meta, "cc_conversation_id");
    if was == reported {
        // THE OWNER RE-CONFIRMING ITS OWN CLAIM (AMUX-3897). This path used to
        // write nothing, which is why a claim had no age and therefore no way
        // to expire. Throttled: a lane reports every few seconds and this is a
        // file write, so refresh only once a minute. The staleness window is
        // measured in tens of minutes, so a stamp up to 60s behind changes no
        // verdict.
        let now = crate::config::now_f64() as i64;
        if now - meta_i64(&meta, "cc_conversation_confirmed_at") >= 60 {
            update_meta(name, &[("cc_conversation_confirmed_at", json!(now))]);
        }
        return ConvAdopt::Unchanged;
    }
    // The transcript outlives the claim: an id nobody claims any more, or whose
    // claim went stale, can still be another worker's conversation.
    let transcript = find_conversation_jsonl(&super::super::claude_config::for_session(name).join("projects"), reported);
    if let Some(owner) = transcript.and_then(|t| conversation_of_another_worker(name, &t, &|_| false)) {
        if first_in_window("conv_adopt_other_worker", &format!("{name}:{reported}"), 3600.0) {
            tracing::warn!(session = name, conv_id = reported, %owner, measured = true, n_considered = 1,
                verdict = "conversation_adopt_refused_other_worker",
                "a report named a conversation that carries another worker's name; this worker keeps its own");
        }
        return ConvAdopt::Conflict { owner };
    }
    let owner = conversation_owned_by_other(reported, name);
    if !owner.is_empty() {
        let now = crate::config::now_f64() as i64;
        let confirmed_at = meta_i64(&load_meta(&owner), "cc_conversation_confirmed_at");
        match conv_claim_verdict(confirmed_at, now, conv_claim_stale_s()) {
            ConvClaim::StampAndRefuse => {
                // A claim from before confirmation tracking. Its age is unknown,
                // and "unknown" must not read as "stale" — that would hand a
                // live lane's conversation away on the first report after a
                // deploy. Start the clock and refuse; a live owner refreshes it
                // within seconds, a dead one ages out once.
                update_meta(&owner, &[("cc_conversation_confirmed_at", json!(now))]);
                tracing::warn!(
                    target: "staged_guard",
                    "[conv-adopt/AMUX-3897] session={} reported conv_id={} claimed by '{}', whose \
                     claim predates confirmation tracking — clock started, REFUSED for now. If \
                     '{}' is not really on that conversation this clears itself in {}s.",
                    name, reported, owner, owner, conv_claim_stale_s(),
                );
                return ConvAdopt::Conflict {
                    owner: owner.clone(),
                };
            }
            ConvClaim::Takeover => {
                tracing::warn!(
                    target: "staged_guard",
                    "[conv-adopt/AMUX-3897] TAKEOVER: session={} adopted conv_id={} from lane \
                     '{}', which had not re-confirmed it for {}s (window {}s). A live lane \
                     reports its id every few seconds, so '{}' is no longer on this \
                     conversation. '{}' was blind to the staged guard until now.",
                    name, reported, owner, now - confirmed_at, conv_claim_stale_s(), owner, name,
                );
                update_meta(&owner, &[("cc_conversation_id", json!(""))]);
            }
            ConvClaim::Refuse => {
                tracing::warn!(
                    target: "staged_guard",
                    "[conv-adopt/AMUX-2936] session={} reported conv_id={} but lane '{}' already \
                     claims it and re-confirmed {}s ago — REFUSED. Two lanes pointing at one \
                     conversation both resume it, and the staged guard would attribute one \
                     lane's edits to the other. '{}' stays blind until the conflict is resolved.",
                    name, reported, owner, now - confirmed_at, name,
                );
                return ConvAdopt::Conflict {
                    owner: owner.clone(),
                };
            }
        }
    }
    update_meta(
        name,
        &[
            ("cc_conversation_id", json!(reported)),
            // Adoption IS a confirmation, and without this the freshly adopted
            // claim would read as age-unknown to the next lane that reports it.
            (
                "cc_conversation_confirmed_at",
                json!(crate::config::now_f64() as i64),
            ),
        ],
    );
    // Countable, because "how many lanes healed and how many are still blind" is
    // the question AMUX-2936 could not answer for want of a trace. `was.empty()`
    // is the discriminator that matters: it means a lane the guard could not see
    // is now visible, i.e. an absorption window just closed.
    tracing::info!(
        target: "staged_guard",
        "[conv-adopt/AMUX-2936] session={} adopted self-reported conv_id={} (previous: {}) — {}",
        name,
        reported,
        if was.is_empty() { "none" } else { &was },
        if was.is_empty() {
            "lane was BLIND to the staged guard and is now resolvable"
        } else {
            "lane moved to a new conversation"
        },
    );
    ConvAdopt::Adopted { was }
}

pub(crate) fn tracked_files_mutate(name: &str, method: &Method, body: &Value) -> Response {
    let mut meta = load_meta(name);
    let mut tracked: Vec<String> = meta
        .get("tracked_files")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let files: Vec<String> = match body.get("files") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        _ => vec![],
    };
    if *method == Method::POST {
        let conv_id = body_str(body, "conversation_id").trim().to_string();
        let conv_re = cached_re!(r"^[0-9a-fA-F-]{8,64}$");
        if !conv_id.is_empty() && conv_re.is_match(&conv_id) {
            let owner = conversation_owned_by_other(&conv_id, name);
            if owner.is_empty() {
                meta.insert("cc_conversation_id".into(), json!(conv_id));
            }
            // Owned by another session: refuse to adopt (cross-link guard,
            // py:75437) — silently, matching Python (it only logs).
        }
        let cwd = body_str(body, "cwd").trim().to_string();
        if !cwd.is_empty() && cwd.starts_with('/') {
            meta.insert("cc_cwd".into(), json!(cwd));
        }
        for fp in files {
            if !fp.is_empty() && !tracked.contains(&fp) {
                tracked.push(fp);
            }
        }
    } else {
        let remove: std::collections::BTreeSet<&String> = files.iter().collect();
        tracked.retain(|f| !remove.contains(f));
    }
    meta.insert("tracked_files".into(), json!(tracked));
    save_meta(name, &meta);
    j200(json!({"ok": true, "files": tracked}))
}

// ---------------------------------------------------------------------------
// steer POST/DELETE (py:75463-75533).
// ---------------------------------------------------------------------------

/// Was this queue row enqueued by AMUX ITSELF (board-drive, a schedule,
/// commit-nudge, auto-compact, status-request…) rather than by a human?
///
/// The owner 2026-08-11, on a scheduler board-push sitting in tailspin's
/// user-facing queue as "1 queued": "board pushes should be system level not
/// queues". The delivery mechanism is the same (turn-boundary steering); the
/// SURFACE must not be — a system push counted with human messages reads as
/// something a person queued, and "Clear all" could silently discard the
/// fleet's own drive prompts alongside a stray draft.
///
/// The discriminator is the guard every system enqueuer already stamps.
/// Human paths enqueue with guard "" — or "selector-answer", which is human
/// INTENT (their answer to a picker) wearing a dedupe guard. The SQL
/// predicate in the clear-all below must stay the mirror of this.
pub(crate) fn steer_guard_is_system(guard: &str) -> bool {
    !guard.is_empty() && guard != "selector-answer"
}

/// The outcome of a queued message somebody removed before it was delivered.
pub(crate) const STEER_REMOVED: &str = "void:removed by request";

/// Record queued rows about to be deleted as removed. Without this the delete
/// left no trace: the Messages row read `queued` for good, `amux requests` kept
/// the request open, and a removed message looked exactly like a lost one
/// (MSG-155775, velocity audit 2026-12-18). The 0086 trigger turns the `void:`
/// outcome into delivery `voided` on the linked Messages row.
pub(super) fn record_steer_removed(conn: &rusqlite::Connection, filter: &'static str, key: &str) -> rusqlite::Result<()> {
    let rows: Vec<(String, String)> = conn
        .prepare(&format!("SELECT id, text FROM steering_queue WHERE {filter}"))?
        .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, text) in rows {
        conn.execute(
            "INSERT OR REPLACE INTO steering_history(id,session,text,queued_at,delivered_at,outcome,guard,sender) \
             SELECT id,session,?2,queued_at,?3,?4,guard,sender FROM steering_queue WHERE id=?1",
            rusqlite::params![id, redact_secrets(&text), now_f64(), STEER_REMOVED],
        )?;
    }
    Ok(())
}

/// OWNER @-MENTION GRANTS (api/mention_grants.rs). Only the owner's own
/// dashboard input creates one: owner origin, no worker header, and the UI
/// token. A worker's sends never pass. Called from BOTH owner input paths:
/// `send_post`, and the steering queue's POST, which the composer uses while
/// the worker is busy. Before 2026-12-23 only `send_post` called it, so an
/// owner message that queued behind a running turn ("get @<worker> to create
/// the doc") granted nothing and the worker's send was refused at the group
/// boundary. A message that names a worker but grants nothing logs
/// `owner_mention_grant_skipped` with the reason; a grant logs
/// `owner_mention_grant_created` (mention_grants::record).
pub(crate) fn owner_mention_grants(
    state: &AppState,
    name: &str,
    headers: &HeaderMap,
    body: &Value,
    text: &str,
    owner_origin: bool,
    via: &'static str,
) -> Vec<super::super::mention_grants::Grant> {
    if !text.contains('@') {
        return vec![];
    }
    let mentioned = super::super::mention_grants::mentioned_workers(text, name, |w| {
        valid_session_name(w) && env_path(w).exists()
    });
    if mentioned.is_empty() {
        return vec![];
    }
    let skip = if !owner_origin {
        Some("not_owner_origin")
    } else if !hdr_worker(headers).is_empty() {
        Some("worker_header")
    } else if !body_str(body, "source_session").is_empty() {
        Some("source_session")
    } else if is_chat_companion(name) {
        Some("chat_companion")
    } else if !owner_ui_proof(state, headers) {
        Some("no_ui_proof")
    } else {
        None
    };
    if let Some(reason) = skip {
        tracing::info!(session = name, via, reason, mentioned = ?mentioned, measured = true,
            n_considered = mentioned.len(), verdict = "owner_mention_grant_skipped",
            "a message named a worker with @, but it was not the owner's own input, so no grant was made");
        return vec![];
    }
    super::super::mention_grants::record(&crate::config::amux_home(), name, &mentioned, now_f64() as i64)
}

pub(crate) async fn steer_mutate(
    state: &AppState,
    name: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &Value,
) -> Response {
    if *method == Method::DELETE {
        let msg_id = body_str(body, "id");
        let sent = body.get("sent").map(py_truthy).unwrap_or(false);
        let include_system = body.get("include_system").map(py_truthy).unwrap_or(false);
        let session = name.to_string();
        let id2 = msg_id.clone();
        // Read after the writer returns, never inside it: the writer thread is
        // the only one that stores, and the await point orders the load after
        // the store. Two counters rather than one packed word, because the
        // response prints them as two numbers and a reader debugging this
        // should not have to unpack anything.
        let n_cleared = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
        let n_spared = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
        let (n_cleared_w, n_spared_w) = (n_cleared.clone(), n_spared.clone());
        let reply = state
            .store
            .write_async(move |conn| {
                let (n_cleared, n_spared) = (&n_cleared_w, &n_spared_w);
                ensure_fleet_tables(conn)?;
                let mut sent_row: Option<(String, f64)> = None;
                // AMUX-3562: this path reads the row itself rather than calling
                // steer_row_source, because it already has a SELECT here and a
                // second one would be a second spelling of the same lookup. Same
                // rule though — read BEFORE the DELETE.
                let mut sent_src: (Option<String>, Option<String>) = (None, None);
                let removed: i64;
                // WHAT THE CLEAR-ALL DID NOT TOUCH, counted before the DELETE.
                // A clear-all that spares system rows can honestly report
                // `cleared: 0` on a lane with 21 queued messages, and until
                // this number existed there was nothing in the response that
                // told the caller why (AMUX-5013). Measured on the live DB:
                // all 61 rows parked behind paused lanes are system rows, so
                // `cleared: 0` is the ONLY answer that path can give them.
                let mut spared: i64 = 0;
                if !id2.is_empty() {
                    sent_row = conn
                        .query_row(
                            "SELECT text, queued_at FROM steering_queue WHERE id=? AND session=?",
                            rusqlite::params![id2, session],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)),
                        )
                        .ok();
                    sent_src = steer_row_source(conn, &id2);
                    if !sent {
                        record_steer_removed(conn, "id=?1", &id2)?;
                    }
                    removed = conn.execute("DELETE FROM steering_queue WHERE id=?", [&id2])? as i64;
                } else if include_system {
                    record_steer_removed(conn, "session=?1", &session)?;
                    removed = conn.execute("DELETE FROM steering_queue WHERE session=?", [&session])? as i64;
                } else {
                    // Clear-all spares SYSTEM rows (board pushes, schedules —
                    // mirror of steer_guard_is_system): a human clearing their
                    // queue is discarding THEIR drafts, not amux's drive
                    // prompts. Per-row ✕ still removes anything by id, and
                    // include_system:true asks for the full sweep explicitly.
                    spared = conn.query_row(
                        "SELECT COUNT(*) FROM steering_queue WHERE session=? \
                         AND NOT (COALESCE(guard,'')='' OR guard = 'selector-answer')",
                        [&session],
                        |r| r.get::<_, i64>(0),
                    )?;
                    record_steer_removed(
                        conn, "session=?1 AND (COALESCE(guard,'')='' OR guard = 'selector-answer')", &session)?;
                    removed = conn.execute(
                        "DELETE FROM steering_queue WHERE session=? \
                         AND (COALESCE(guard,'')='' OR guard = 'selector-answer')",
                        [&session],
                    )? as i64;
                }
                if let Some((text, queued_at)) = sent_row.filter(|_| sent) {
                    let hid = id2.clone();
                    // AMUX-3919: the sixth writer, and the last one that left
                    // `outcome` NULL. This row IS a delivery — the caller asked
                    // for the queued row to be sent as it was dequeued — so it
                    // must not be indistinguishable from a void or from a
                    // delivery whose outcome went unrecorded. Named for the path
                    // rather than a bare "sent", because the turn-boundary
                    // drain and an operator sending a row by hand are different
                    // facts and a reader grouping by outcome should see both.
                    conn.execute(
                        "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
                         VALUES(?,?,?,?,?,?,?,?)",
                        rusqlite::params![
                            hid, session, redact_secrets(&text), queued_at, now_f64(),
                            "sent (dequeued by request)", sent_src.0, sent_src.1
                        ],
                    )?;
                }
                // THE NUMBER THE DELETE ALREADY RETURNED, carried out rather
                // than recomputed. The earlier note here rejected "smuggle the
                // count through WriteReply.applied" as racy, which is true of a
                // SECOND read and not of this one: `removed` is rusqlite's own
                // row count from the statement inside the transaction, so
                // publishing it races with nothing. Collapsing it to a bool
                // made the response say `cleared: 1` for a 21-row drain.
                n_cleared.store(removed, std::sync::atomic::Ordering::SeqCst);
                n_spared.store(spared, std::sync::atomic::Ordering::SeqCst);
                Ok(crate::db::WriteOutcome { applied: removed > 0, events: vec![] })
            })
            .await;
        return match reply {
            Ok(_) => {
                let cleared = n_cleared.load(std::sync::atomic::Ordering::SeqCst);
                if cleared > 0 && !sent {
                    tracing::info!(session = %name, queue_id = %msg_id, cleared, measured = true, n_considered = cleared,
                        verdict = "steering_removed_by_request",
                        "queued messages were removed before delivery; their Messages rows read voided");
                }
                let spared = n_spared.load(std::sync::atomic::Ordering::SeqCst);
                // `spared` rides along so `cleared: 0` explains itself. A
                // clear-all on a lane holding nothing but system rows is a
                // legitimate no-op, and without the second number it is
                // indistinguishable from a broken route.
                j200(json!({"ok": true, "cleared": cleared, "spared_system": spared}))
            }
            Err(e) => jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        };
    }
    if *method == Method::POST {
        if let Some(refusal) = probe_refusal(state, name, headers, &body_str(body, "text")).await {
            return refusal;
        }
        if let Some(refusal) = isolated_peer_refusal(state, name, headers).await {
            return refusal;
        }
        let mut text = body_str(body, "text");
        if text.is_empty() {
            return jresp(StatusCode::BAD_REQUEST, json!({"error": "missing 'text'"}));
        }
        if let Some(refusal) = goal_length_refusal(name, &text) {
            return refusal;
        }
        let client_id: String = body_str(body, "msg_id").trim().chars().take(64).collect();
        // Strip [no-board] before ENQUEUE (AC-183): decide, then strip.
        //
        // CARRIED, NOT DISCARDED (AMUX-4555). This was `_skip_board`: computed
        // correctly and then thrown away, because the record below hardcoded
        // `false`. The consequence is not that a card appears — for substantive
        // work the card is deliberate, and `record_rejected_cardless_receipt`
        // is supposed to say so. The consequence is that the receipt could
        // never fire from a queued send, and every `task.cardless` event it
        // produced claimed `requested_no_board: false` about a send that had
        // requested exactly that. Measured 2026-09-16: 0
        // `task.cardless_rejected` events in the table, ever, and 223 of 224
        // `task.cardless` events in 7 days carrying a hardcoded false.
        let skip_board =
            body.get("no_board").map(py_truthy).unwrap_or(false) || no_board_re().is_match(&text);
        if !session_is_isolated(name) && no_board_re().is_match(&text) {
            text = no_board_re().replace(&text, "").trim().to_string();
            if text.is_empty() {
                return jresp(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "message is empty after removing [no-board]"}),
                );
            }
        }
        // THE POINT OF SEND is where the sender's belief is formed, so it is the
        // only place a correction is free (AMUX-2785). This handler used to
        // answer "queued for next turn boundary" unconditionally — for a lane
        // that was merely busy (true) and for one that was stopped or not a
        // worker at all (false, and false for as long as anyone cared to wait:
        // 15 hours, in the incident this card was cut from).
        let blocked = lane_block_reason(name).await;
        // ARCHIVED IS REFUSED, NOT QUEUED (AMUX-2796). The other blocked
        // reasons are temporary — a stopped lane is routinely started minutes
        // later, so storing the message and telling the truth about it beats
        // dropping it. `archived` is not temporary: nothing wakes an archived
        // lane, un-archiving is a human's call (ethos rule 8), and the row
        // becomes immortal. Two were sitting ~16h old when this was found, each
        // regenerating stall warnings, autofix cards and `steering.stalled`
        // events that could never clear.
        //
        // `auto_deliver` has always refused archived lanes; this path queued
        // them. Two spellings of one rule, and the queue got the wrong one.
        if blocked == Some("archived") {
            return jresp(
                StatusCode::CONFLICT,
                json!({
                    "ok": false,
                    // The refusal wording, not the queued-behind-a-block wording
                    // (AF-188). This said "The message is stored" while the
                    // `hint` three lines below said "Nothing was queued" — one
                    // body, two contradictory claims about the same message.
                    "error": block_reason_refused("archived", name),
                    "blocked_reason": "archived",
                    "deliverable": false,
                    "hint": "Un-archive the worker first if this message should reach it — \
                             that is a human's call, not something a send should do implicitly. \
                             Nothing was queued, so nothing will sit undelivered.",
                }),
            );
        }
        let dedup_id = if client_id.is_empty() {
            String::new()
        } else {
            format!("steer:{client_id}")
        };
        if let Some(response) = send_dedup_gate(state, name, &dedup_id).await {
            return response;
        }
        // IS THIS A PICKER ANSWER? Decide NOW, while the picker is still on
        // screen — intent is only knowable at the moment it existed (AMUX-2823).
        // The `selector-answer` guard also dedupes: at most one pending menu
        // answer per lane, which is the right cardinality for a keypress.
        let picker_answer = if session_is_isolated(name) {
            false
        } else {
            let pane = tmux_capture_live_frame(name).await;
            answers_visible_picker(&text, &pane)
        };
        let guard = if picker_answer { "selector-answer" } else { "" };
        // The enqueue can REFUSE (AF-188). Unwrapping the Result into the
        // response body serialized it as {"Ok": "steer-..."}, so `id` stopped
        // being a string and every consumer reading `v["id"].as_str()` got None
        // — caught by `file_backed_verbs_roundtrip_hermetically`, which is the
        // only test that drives this endpoint end to end.
        //
        // A refusal here is not reachable today (the archived pre-check above
        // catches the one case this path can hit), but it must not become a
        // silent 200 with a null id if that pre-check is ever removed.
        let sender = if super::super::org::local_member_actor(headers).is_some() {
            String::new()
        } else {
            hdr_worker(headers)
        };
        // The owner's composer queues here while the worker is busy; its
        // @-mentions open the same one-way grant a direct send does.
        let made = owner_mention_grants(state, name, headers, body, &text,
            sender.is_empty(), "steer");
        if !made.is_empty() && !session_is_isolated(name) {
            text.push_str(&super::super::mention_grants::delivery_note(&made));
        }
        if sender.is_empty() {
            stamp_human_author(name, headers, &mut text);
        }
        let peer_coordination =
            !sender.is_empty() && !crate::db::board_store::board_delegation_allowed(Some(name));
        let msg_id = match steer_enqueue(state, name, &text, guard, &sender).await {
            Ok(id) => id,
            Err(reason) => {
                send_dedup_forget(state, name, &dedup_id).await;
                // Isolation answers 403 isolated_target here too, the same as
                // the peer gate and `send_failure_status` (AMUX-5241).
                let code = send_failure_code(reason);
                let mut body = json!({
                    "ok": false,
                    "error": block_reason_refused(reason, name),
                    "blocked_reason": reason,
                    "deliverable": false,
                });
                if let Some(c) = code {
                    body["code"] = json!(c);
                }
                return jresp(
                    if code.is_some() { StatusCode::FORBIDDEN } else { StatusCode::CONFLICT },
                    body,
                );
            }
        };
        send_dedup_accept(state, name, &dedup_id, &msg_id).await;
        // The sessions list carries each worker's queue and is cached for 2s,
        // as for the edit in steer_edit_response: the dashboard refetches once
        // on message.queued, and without this it got the list from before the
        // message and had no reason to ask again (steering-edit red on main,
        // runs 44856032789 and 44866191571, 2026-11-21). The new queue is laid
        // over the list being served, so the refetch has it at once and no
        // reader waits for a fleet build (5 to 15 s live, 2026-12-18).
        let overlaid = crate::api::sessions_legacy::overlay_steering_queue(&state.store, name).await;
        tracing::info!(session = name, id = %msg_id, measured = true, n_considered = 1,
            sessions_queue_overlaid = overlaid, verdict = "steering_queued", "a steering message was queued");
        let deliver_at = steer_deliver_at_from(body, now_f64()).unwrap_or(0.0);
        if deliver_at > 0.0 {
            let id2 = msg_id.clone();
            let _ = state
                .store
                .write_async(move |conn| {
                    conn.execute(
                        "UPDATE steering_queue SET deliver_at=?1 WHERE id=?2",
                        rusqlite::params![deliver_at, id2],
                    )?;
                    Ok(crate::db::WriteOutcome {
                        applied: true,
                        events: vec![],
                    })
                })
                .await;
        }
        // EVERY ACCEPTED STEER IS A MESSAGE (AF-1719). This was recorded only
        // with record_history, which the dashboard sets and an API caller does
        // not, so a steer from a worker or an outside client (Muse) left no
        // cmd_history row: nothing to show in Messages and no row id for
        // GET /api/history/{id}/reply to correlate the worker's answer with.
        // The arms match the send route's (AMUX-5030): the owner's dashboard,
        // a worker by its header, else owner input through the API.
        let record_history = body.get("record_history").map(py_truthy).unwrap_or(false);
        let history_id: i64;
        {
            let email = headers
                .get("x-amux-user-email")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let history_type = if sender.is_empty() { "user" } else { "session" };
            let history_origin = if !sender.is_empty() {
                sender.as_str()
            } else if record_history {
                email
            } else {
                tracing::warn!(session = name, measured = true, n_considered = 1, verdict = "steer_unidentified_recorded",
                    "a steer with no worker identity and no record_history was queued; recorded as owner input via the API");
                UNIDENTIFIED_SEND_ORIGIN
            };
            // QUEUED, not direct (AF-159). `steer_enqueue` above put this on the
            // steering queue; nothing has been submitted to the lane. Recording
            // it as `direct` with a blank verdict is what made 144 of 479
            // `type='user'` rows over 7 days unreadable — blank is the CORRECT
            // value for a queued message and a hole for a direct one, and one
            // label made it mean both.
            let row_id = cmd_hist_record_with_id(
                state,
                name,
                &text,
                history_type,
                history_origin,
                skip_board,
                DeliveryMeta::queued(now_i64() * 1000),
            )
            .await;
            link_queued_message(state, name, row_id, &msg_id).await;
            history_id = row_id;
            // Autotask/labelling: Python's model-call feature — gap named in
            // the module doc.
        }
        // AN IDLE LANE IS A BOUNDARY NOW, not at the next timer pass. Off the
        // request path: the response still says "queued", and the delivery
        // records itself exactly as an idle-hook drain does.
        if blocked.is_none() && deliver_at == 0.0 {
            let (st, lane, id) = (state.clone(), name.to_string(), msg_id.clone());
            crate::db::interactions::spawn(async move {
                steer_try_deliver_now(&st, &lane, &id).await;
            });
        }
        return j200(json!({
            "ok": true,
            "id": msg_id,
            // The Messages row this steer became; its reply is at
            // GET /api/history/{history_id}/reply. Absent if the write failed.
            "history_id": (history_id > 0).then_some(history_id),
            // `ok` stays true and the row is still stored: a stopped lane is
            // routinely started minutes later, and dropping the message would
            // trade a false promise for real data loss. What changes is that the
            // response stops CLAIMING a boundary is coming.
            "deliverable": blocked.is_none(),
            "blocked_reason": blocked,
            "deliver_at": (deliver_at > 0.0).then_some(deliver_at),
            "message": match blocked {
                None => if deliver_at > 0.0 {
                    format!("queued — delivers to '{name}' at its first turn boundary after {}", format_local_time(deliver_at))
                } else {
                    format!("queued — delivers to '{name}' at its next turn boundary")
                },
                Some(r) => block_reason_explain(r, name),
            },
            // Absent unless it applies (AMUX-4555).
            "no_board_refused": no_board_refusal_notice(skip_board, &text, peer_coordination),
        }));
    }
    if *method == Method::PATCH {
        let msg_id = body_str(body, "id");
        if msg_id.is_empty() {
            return jresp(StatusCode::BAD_REQUEST, json!({"error": "missing 'id'"}));
        }
        // {id, text}: edit a queued message before it is delivered (owner,
        // 2026-10-25: "make it so i can edit steering/queued messages").
        if body.get("text").is_some() {
            return steer_edit_response(state, name, &msg_id, &body_str(body, "text")).await;
        }
        let Some(deliver_at) = steer_deliver_at_from(body, now_f64()) else {
            return jresp(
                StatusCode::BAD_REQUEST,
                json!({"error": "give 'delay_s' (seconds from now, 0 clears) or 'deliver_at' (epoch seconds)"}),
            );
        };
        let session = name.to_string();
        let id2 = msg_id.clone();
        let reply = state
            .store
            .write_async(move |conn| {
                let changed = conn.execute(
                    "UPDATE steering_queue SET deliver_at=?1, delay_after_idle_s=0 WHERE id=?2 AND session=?3",
                    rusqlite::params![deliver_at, id2, session],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: changed > 0,
                    events: vec![],
                })
            })
            .await;
        return match reply {
            Ok(o) if o.applied => j200(json!({
                "ok": true,
                "id": msg_id,
                "deliver_at": (deliver_at > 0.0).then_some(deliver_at),
            })),
            Ok(_) => jresp(
                StatusCode::NOT_FOUND,
                json!({"error": "message not found in queue"}),
            ),
            Err(e) => jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        };
    }
    jresp(
        StatusCode::METHOD_NOT_ALLOWED,
        json!({"error": "method not allowed"}),
    )
}

/// What editing one queued message did.
#[derive(Debug, PartialEq)]
pub(crate) enum SteerEdit {
    /// Rewritten; the id of its Messages row, when it has one.
    Edited(Option<i64>),
    /// No such row: it was delivered or removed first.
    Gone,
    /// amux's own drive prompt, which only amux writes.
    System,
    /// Delivery has claimed it and may already be typing it.
    Delivering,
}

/// Rewrite a queued steering message, and its Messages row so the log shows
/// what will actually be sent. A row delivery has claimed (`delivering_since`)
/// is refused rather than edited behind the delivery's back.
pub(crate) fn steer_edit_in(conn: &rusqlite::Connection, session: &str, id: &str, text: &str) -> rusqlite::Result<SteerEdit> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, Option<f64>)> = conn
        .query_row(
            "SELECT COALESCE(guard,''), delivering_since FROM steering_queue WHERE id=?1 AND session=?2",
            rusqlite::params![id, session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((guard, delivering)) = row else { return Ok(SteerEdit::Gone) };
    if steer_guard_is_system(&guard) {
        return Ok(SteerEdit::System);
    }
    if delivering.is_some() {
        return Ok(SteerEdit::Delivering);
    }
    let n = conn.execute(
        "UPDATE steering_queue SET text=?1 WHERE id=?2 AND session=?3 AND delivering_since IS NULL",
        rusqlite::params![text, id, session],
    )?;
    if n == 0 {
        return Ok(SteerEdit::Delivering);
    }
    let hist: Option<i64> = conn
        .query_row(
            "SELECT id FROM cmd_history WHERE queue_id=?1 AND delivery='queued'",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(h) = hist {
        conn.execute("UPDATE cmd_history SET text=?1 WHERE id=?2", rusqlite::params![text, h])?;
    }
    Ok(SteerEdit::Edited(hist))
}

pub(super) async fn steer_edit_response(state: &AppState, name: &str, msg_id: &str, text: &str) -> Response {
    let text = text.trim_end().to_string();
    if text.trim().is_empty() {
        return jresp(StatusCode::BAD_REQUEST, json!({"error": "the text is empty; remove the message instead"}));
    }
    let out = std::sync::Arc::new(std::sync::Mutex::new(None));
    let (session, id, t, slot) = (name.to_string(), msg_id.to_string(), text.clone(), out.clone());
    let reply = state
        .store
        .write_async(move |conn| {
            let r = steer_edit_in(conn, &session, &id, &t)?;
            let events = match &r {
                SteerEdit::Edited(Some(h)) => vec![crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Message,
                    entity_id: format!("MSG-{h}"),
                    mutation: amux_core::revision::MutationKind::Updated,
                    payload: None,
                }],
                _ => vec![],
            };
            let applied = matches!(r, SteerEdit::Edited(_));
            *slot.lock().unwrap() = Some(r);
            Ok(crate::db::WriteOutcome { applied, events })
        })
        .await;
    let outcome = out.lock().unwrap().take();
    // The sessions list carries each worker's queue and is cached for 2s: an
    // edit that does not invalidate it is painted back to the old text by the
    // dashboard's next poll (steering-edit flaked red on main, 2026-10-25).
    let overlaid = matches!(outcome, Some(SteerEdit::Edited(_)))
        && crate::api::sessions_legacy::overlay_steering_queue(&state.store, name).await;
    tracing::info!(session = name, id = msg_id, outcome = ?outcome, measured = reply.is_ok(), n_considered = 1,
        sessions_queue_overlaid = overlaid, verdict = "steering_edited", "a queued steering message was edited");
    match (reply, outcome) {
        (Err(e), _) => jresp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
        (Ok(_), Some(SteerEdit::Edited(h))) => {
            j200(json!({"ok": true, "id": msg_id, "text": text, "message_id": h.map(|h| format!("MSG-{h}"))}))
        }
        (Ok(_), Some(SteerEdit::System)) => jresp(StatusCode::FORBIDDEN,
            json!({"error": "a system push is amux's own prompt and cannot be edited"})),
        (Ok(_), Some(SteerEdit::Delivering)) => jresp(StatusCode::CONFLICT,
            json!({"error": "already being delivered; it can no longer be edited"})),
        (Ok(_), _) => jresp(StatusCode::NOT_FOUND, json!({"error": "message not found in queue (already delivered?)"})),
    }
}

// ---------------------------------------------------------------------------
// POST verbs (py:75534-76326).
// ---------------------------------------------------------------------------

pub(super) async fn post_dispatch(
    state: &AppState,
    name: &str,
    action: &str,
    headers: &HeaderMap,
    body: &Value,
) -> Response {
    match action {
        "transcripts" => match backup_session_jsonl(name, "manual") {
            Some(path) => j200(json!({"ok": true, "path": path})),
            None => j200(json!({"ok": false, "message": "nothing to backup"})),
        },
        "send" => send_post_detached(state, name, headers, body).await,
        "instructions" => {
            if let Some(r) = context_write_refused(headers, "worker", name, "instructions") {
                return r;
            }
            instructions_post_verb(state, name, body).await
        }
        "keys" => keys_verb(name, body).await,
        "answer" => answer_verb(name, body).await,
        "resize" => resize_verb(name, body).await,
        // "agent-nav" DELETED (ARE-7): it drove Claude Code's subagents panel
        // by pane-verified keystrokes, keyed on a "⏺ main" row the TUI no
        // longer renders — 0 of 50 sessions matched, so the verb was wired
        // end-to-end and reached nobody. The durable replacement is
        // GET .../subagents (AMUX-2635). Resurrection: git log -S agent_nav.
        "memory" => {
            if let Some(r) = context_write_refused(headers, "worker", name, "memory (worker scope)") {
                return r;
            }
            let resp = memory_post_verb(name, body, &memory_actor(headers));
            // The OWNER changing a worker's memory reaches the running worker
            // now; a worker writing its own memory needs no notice of it.
            let origin = hdr_worker(headers);
            if !resp.status().is_success() || origin == name {
                return resp;
            }
            let live = refresh_scoped_context(state, &[name.to_string()], "memory (worker scope)", &origin).await;
            let isolated: Vec<&str> = if session_is_isolated(name) { vec![name] } else { vec![] };
            j200(json!({
                "ok": true,
                "affected_workers": [name],
                "delivered_live": live,
                "isolated_not_reached": isolated,
                "takes_effect": SCOPED_CONTEXT_TAKES_EFFECT,
            }))
        }
        "git" => git_checkout_verb(name, body).await,
        "git-push" => git_push_verb(state, name).await,
        "worktree" => worktree_widen_verb(name, body).await,
        "start" => {
            // RESPOND BEFORE THE CHOREOGRAPHY (AMUX-2557): validations
            // inline, launch in the background, instant 202.
            let cfg = parse_env(name);
            let wd0 = cfg.get_or("CC_DIR", "").trim().to_string();
            if !wd0.is_empty() && !expanduser(&wd0).is_dir() {
                // Missing work directory is a CLIENT validation error (4xx), not a
                // server error (5xx). AMUX-378: this was returning 500 which masked the
                // actual refusal — a client misconfiguration — as a server fault. Return
                // 400 (Bad Request) instead, matching the pattern for other precondition
                // failures on this endpoint (cf. start_block_reason @ line 10918 which
                // returns 409 Conflict). Log the refusal so a sweep can find it.
                tracing::warn!(session = %name, dir = %wd0, "session_start_refused: work directory missing (client config error)");
                return jresp(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "message": format!("work dir missing: {wd0}")}),
                );
            }
            // A start that CANNOT succeed must say so NOW, not answer an
            // optimistic 202 and no-op in the background (AMUX-3364). The cheap
            // preconditions are knowable synchronously, so answer ok:false and
            // WARN — the refusal is now both told to the caller and greppable in
            // server-rs.log (`session_start_refused`), where before it was
            // invisible on both channels.
            if let Some(reason) = start_block_reason(name, &cfg) {
                tracing::warn!(session = %name, reason = %reason, "session_start_refused: /start cannot launch this session");
                return jresp(StatusCode::CONFLICT, json!({"ok": false, "error": reason}));
            }
            // Same for a customer-boundary worker under enforce on a host with
            // no isolation runner (governance PR 17).
            if let Some(reason) = super::super::customer_isolation::start_refusal(&home(), name) {
                tracing::warn!(session = %name, measured = true, n_considered = 1,
                    verdict = "customer_isolation_start_refused", reason = %reason,
                    "session_start_refused: /start cannot launch this session");
                return jresp(StatusCode::CONFLICT, json!({"ok": false, "error": reason, "code": "customer_isolation_no_runner"}));
            }
            if body.get("force").and_then(Value::as_bool) != Some(true) && !is_running(name).await {
                if let Some(refusal) = super::super::idle_workers::memory_refusal(state, name).await {
                    return refusal;
                }
            }
            let prompt = body_str(body, "prompt");
            update_meta(name, &[("boot_start_scheduled", json!(true))]);
            if !prompt.is_empty() {
                // The create modal's prompt enters through /start rather than
                // /send; it is queued AND recorded (queue_owner_start_prompt),
                // so it is a Messages row and counts as the owner's last message.
                let author = owner_message_author(headers);
                let queued =
                    queue_owner_start_prompt(state, name, &prompt, &author, "start").await;
                if !queued.0 {
                    update_meta(name, &[("boot_start_scheduled", json!(false))]);
                    return jresp(StatusCode::CONFLICT, json!({"ok":false,"error":queued.1}));
                }
            }
            let st2 = state.clone();
            let n = name.to_string();
            crate::db::interactions::spawn(async move {
                let (ok, msg) = start_session_as("api-start", &st2, &n, "", false).await;
                if !ok {
                    // A background failure must still be SEEN (ethos rule 4).
                    // The event stream alone was not enough (AMUX-3364): a
                    // `server-rs.log` sweep found nothing, so a start that
                    // spawned nothing read as success. WARN to the log too, so
                    // the class is greppable (`session_start_failed`) without
                    // opening the event store.
                    tracing::warn!(session = %n, reason = %chars_truncate(&msg, 200), "session_start_failed: /start spawned nothing");
                    emit_event(
                        &st2,
                        &n,
                        "session.start_failed",
                        Some(json!({"message": chars_truncate(&msg, 200)})),
                        None,
                        "api-start",
                    )
                    .await;
                }
            });
            let meta = load_meta(name);
            let resumed = !meta_str(&meta, "cc_session_name").is_empty()
                || !meta_str(&meta, "cc_conversation_id").is_empty();
            jresp(
                StatusCode::ACCEPTED,
                json!({"ok": true, "message": "starting", "resumed": resumed}),
            )
        }
        "stop" => {
            if let Some(refusal) = worker_stop_refusal(state, headers, name, None) {
                return refusal;
            }
            // Answered here: the work below runs after the reply, and pausing an
            // attached pane stops nothing, so it would be logged as a stop.
            if !iterm2_id(&parse_env(name)).is_empty() {
                tracing::info!(session = name, measured = true, n_considered = 1, verdict = "iterm2_stop_refused", "stop refused: the pane is the owner's own");
                return jresp(StatusCode::CONFLICT, json!({"ok": false, "error": super::super::iterm2::NOT_OURS_TO_STOP}));
            }
            let st2 = state.clone();
            let n = name.to_string();
            crate::db::interactions::spawn(async move {
                let result = stop_for_pause(&st2, &n).await;
                match result {
                    Ok(()) => {
                        tracing::info!(session = %n, verdict = "stop_process_tree_confirmed");
                        emit_event(&st2, &n, "session.stopped", None, None, "api-stop").await;
                        let _ = crate::db::interactions::progress(&st2.store, "applied").await;
                        // Stopping a process never completes its board work.
                    }
                    Err(error) => {
                        let msg = error.to_string();
                        tracing::warn!(session = %n, reason = %msg, "session_stop_failed");
                        emit_event(
                            &st2,
                            &n,
                            "session.stop_failed",
                            Some(json!({"message": msg})),
                            None,
                            "api-stop",
                        )
                        .await;
                        let _ = crate::db::interactions::progress(&st2.store, "failed").await;
                    }
                }
            });
            jresp(
                StatusCode::ACCEPTED,
                json!({"ok": true, "message": "stopping"}),
            )
        }
        "clear" => clear_verb(name).await,
        "duplicate" => duplicate_verb(state, name, body),
        "clone" => clone_post(state, name, body).await,
        "archive" => {
            if !session_destructive_allowed(state, headers) {
                return jresp(
                    StatusCode::FORBIDDEN,
                    json!({"error": "archiving a session must be initiated by a human in the dashboard; sessions/agents cannot archive sessions (set AMUX_ALLOW_AGENT_SESSION_DELETE=1 to allow automation)"}),
                );
            }
            let cfg = parse_env(name);
            // On a Work terminal a pin is only its place in the list: "End now"
            // is this verb, keeps the conversation, and must still work.
            let pin_holds = cfg.get("CC_PINNED") == Some("1") && !env_flag_on(cfg.get("CC_WORK"));
            if pin_holds && !is_session_blocked(name) {
                return jresp(
                    StatusCode::FORBIDDEN,
                    json!({"error": "cannot archive pinned session — unpin first"}),
                );
            }
            if let Some(refusal) = intent_helper_archive_refusal(name, body) {
                return jresp(StatusCode::CONFLICT, refusal);
            }
            // Archive stops the worker, then records the lifecycle; a dropped
            // request must not end between the two (run_to_completion).
            let (st2, n) = (state.clone(), name.to_string());
            let (ok, msg) = crate::db::interactions::run_to_completion("archive", name, async move {
                let (ok, msg) = archive_session(&st2, &n).await;
                if ok {
                    sync_lifecycle_to_rust_worker(
                        &st2,
                        &n,
                        amux_core::worker::WorkerLifecycle::Archived,
                    )
                    .await;
                }
                (ok, msg)
            })
            .await;
            verb_resp(ok, msg)
        }
        "wake" => {
            if body.get("force").and_then(Value::as_bool) != Some(true) {
                if let Some(refusal) = super::super::idle_workers::memory_refusal(state, name).await {
                    return refusal;
                }
            }
            wake_verb(state, name).await
        }
        "reset" => reset_verb(state, name).await,
        "commit-report" => commit_report_verb(state, name, body).await,
        "report" => report_post(state, name, headers, body).await,
        // AMUX-5234: the PreToolUse AskUserQuestion hook asks whether a /goal
        // is active; if so the question is filed as a board card and denied.
        "owner-ask" => super::super::turn_end::ask_user_question_post(state, name, headers, body).await,
        "apply-template" => apply_template_verb(body),
        "delete" => delete_post(state, name, headers).await,
        // CONVENTIONAL SPELLINGS, routed to the SAME handlers (AMUX-2669/2665).
        //
        // Both of these 404'd/405'd while a non-obvious spelling worked:
        //   rename lived only at PATCH /api/sessions/<n>/config {"rename":...}
        //   delete lived only at POST  /api/sessions/<n>/delete
        // The SPA happened to use the working one, so nothing looked broken —
        // but a script, a runbook, the CLI, or a peer session reaching for the
        // obvious verb got a dead end. That is exactly the shape that cost two
        // lost inter-session messages tonight: POST /api/workers/<n>/send 405'd
        // while /api/sessions/<n>/send answered, and `amux send` degraded to
        // raw tmux without anyone noticing.
        //
        // Aliases, not reimplementations — they call the identical functions,
        // so the two spellings cannot drift into different behaviour.
        "rename" => {
            let to = body_str(body, "name");
            let to = if to.is_empty() {
                body_str(body, "rename")
            } else {
                to
            };
            if to.is_empty() {
                return jresp(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "name is required",
                           "hint": "POST {\"name\": \"<new>\"} (alias of PATCH /config {\"rename\":...})"}),
                );
            }
            rename_session(state, name, &to).await
        }
        _ => not_found(),
    }
}

/// Where the worker templates live: `AMUX_TEMPLATES_DIR`, else
/// `~/.amux/templates` (install.sh syncs the repo's `templates/` there).
///
/// This used to carry a middle rung that canonicalized
/// `~/.local/bin/amux-server.py` and looked beside it — py:143's
/// `TEMPLATES_DIR = Path(__file__).parent / "templates"`. That symlink went
/// away with the Python server at 792ce1f, and nothing replaced the rung, so
/// ALL THREE resolved to nothing and this returned None on every call. The
/// visible effect was `apply-template` answering "template not found" for a
/// perfectly real id — indistinguishable, from the client, from a typo'd one,
/// which is why it sat unnoticed. Verified 2026-08-11 with a control: the real
/// `software-project` and a bogus `zzz-does-not-exist` returned byte-identical
/// 404s.
pub(crate) fn templates_dir() -> Option<PathBuf> {
    if let Some(v) = crate::environment::process("AMUX_TEMPLATES_DIR") {
        let p = PathBuf::from(v);
        if p.is_dir() {
            return Some(p);
        }
    }
    let fallback = home().join("templates");
    if fallback.is_dir() {
        Some(fallback)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Group scoping for worker-to-worker sends (owner, 2026-08-11)
// ---------------------------------------------------------------------------

/// Whether a per-worker env value is switched ON (`1`/`true`/`yes`, quotes and
/// case ignored). The one spelling every boolean CC_* flag is read through here.
pub(crate) fn env_flag_on(v: Option<&str>) -> bool {
    matches!(
        v.map(|s| s.trim().trim_matches('"').to_lowercase())
            .as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Whether a worker runs "isolated" (AMUX-3232): a RAW agent (tmux + the
/// underlying CLI) with the amux harness stripped, and undiscoverable to peers.
///
/// The flag is the per-worker env key `CC_ISOLATED`, the SAME environment
/// primitive that already holds `CC_MCP` / `CC_TAGS` / `CC_ARCHIVED`, so it
/// persists across reload and applies at the next spawn with no new store to
/// keep in step (deliberately not a second spelling in a SQLite column). This
/// function is the single source of truth every isolation decision consults:
/// spawn-env suppression, `--mcp-config`, the peer fleet list, the fleet roster,
/// the peer-send guard, and the status/rate-limit sweep. Isolated owner input
/// never participates in board capture, attribution, or decomposition; only
/// transport receipts and ordinary message history are retained.
///
/// AND WHAT GETS TYPED INTO ITS PANE, which that list did not cover for two
/// months (owner, 2026-08-26: "we have an isolated worker but it still has amux
/// shit", naming gtm-research). Every consumer above is about what the worker is
/// TOLD ABOUT or DISCOVERABLE BY. Measured that day: ZERO of the 15
/// `runtime_jobs` consulted this function, and three of them steer text into
/// sessions — so a lane marked "raw agent, no amux harness" was still receiving
/// board auto-pickup claims. Now:
///
/// - `board_drive` filters them out of `lanes()` — at the SELECTION, not the
///   send. Gating delivery would let auto-pickup CLAIM a card for a lane it then
///   cannot reach, stranding it in `doing`, which is worse than the bug.
///
/// THE SCHEDULER USED TO BE DELIBERATELY NOT FILTERED — the owner reversed that
/// call on 2026-09-17 ("do it", after I asked): isolated now means isolated
/// from a schedule too, not just from amux's own board/commit automation.
/// This paragraph used to argue the opposite ("a schedule is a standing
/// instruction a HUMAN created... not about silently cancelling configuration
/// somebody set up") — that reasoning was sound for the DECISION as stated,
/// and is kept here, struck by the owner's own later call, rather than
/// deleted, so a future reader does not re-derive the same argument and
/// re-revert this.
///
/// Mechanically, by the time of the reversal `deliver_automated` (the
/// scheduler's one delivery entry point) was ALREADY isolation-safe on two of
/// its three paths, as an emergent side effect of `isolation_refusal`
/// (AMUX-3764/3765) rather than a deliberate scheduler carve-in: the
/// stopped-lane auto-wake path passes `SendOrigin::Automation` directly, and
/// the queued-fallback path passes a non-empty `guard`. Only the THIRD path —
/// firing at an exact turn boundary — still got through, because it reused
/// `SendMode::drained()` (built for draining an ALREADY-gated
/// `steering_queue` row, where `origin: Owner` is correct) for a send that
/// had never actually been queued or gated. Fixed at that one call site: same
/// `from_steering`/boundary-race behavior, `origin: Automation` instead of
/// borrowed `Owner`, so `isolation_refusal` now sees it too. Owner peek/send
/// are still untouched — that remains the documented boundary.
///
/// The lesson, since this list is what was wrong: audit an exemption against
/// what still REACHES the thing, not against what the list already names.
/// "Who receives this by default" is ethos rule 1's question, and it applies to
/// exemptions as much as to features.
pub(crate) fn session_is_isolated(name: &str) -> bool {
    env_flag_on(parse_env(name).get("CC_ISOLATED"))
}

/// Why an automated schedule delivery can never reach this lane, or `None`.
///
/// PERMANENT conditions only. `blocked` (on a permission dialog) and `stopped`
/// are deliberately absent: both deliver later, the first when the dialog
/// clears and the second through `send_text`'s auto-wake, so reporting them
/// would be crying wolf over a schedule that is working.
///
/// ONE DEFINITION, TWO READERS (AMUX-4784). [`deliver_automated`] refuses on
/// these, and the `schedule.target_can_receive` invariant reports them. The
/// card that asked for the invariant named the hazard precisely: a check that
/// re-derives deliverability from its own copy of the rules will disagree with
/// the deliverer eventually, and a check that disagrees with the mechanism it
/// describes is the same class of defect one layer up. So both call this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetRefusal {
    /// The schedule names no target at all.
    NoTarget,
    /// No `.env` for that name: nothing registers the lane.
    Unregistered,
    Archived,
    Paused,
    Isolated,
}

impl TargetRefusal {
    /// A stable slug for grouping, distinct from the human sentence.
    pub(crate) fn cause(self) -> &'static str {
        match self {
            TargetRefusal::NoTarget => "no_target",
            TargetRefusal::Unregistered => "unregistered",
            TargetRefusal::Archived => "archived",
            TargetRefusal::Paused => "paused",
            TargetRefusal::Isolated => "isolated",
        }
    }

    /// Whether the lane could ever start receiving again without someone
    /// changing the SCHEDULE. Archived is the one state with no such future,
    /// which is why it is the subset that can be acted on without guessing at
    /// intent; paused and isolated are ordinary temporary states and their
    /// schedules are right to keep their cadence.
    pub(crate) fn is_terminal(self) -> bool {
        matches!(
            self,
            TargetRefusal::Archived | TargetRefusal::Unregistered | TargetRefusal::NoTarget
        )
    }
}

pub(crate) fn schedule_target_refusal(name: &str) -> Option<TargetRefusal> {
    // Each lookup is the one the deliverer already used; the ORDER and the
    // decision live in `target_refusal_from_state` so they can be tested
    // without AMUX_HOME. `session_is_isolated` is delegated to rather than
    // re-reading CC_ISOLATED, so that arm shares its predicate with
    // `isolation_refusal` the way the others share theirs.
    if name.trim().is_empty() {
        return Some(TargetRefusal::NoTarget);
    }
    if !env_path(name).exists() {
        return Some(TargetRefusal::Unregistered);
    }
    let env = parse_env(name);
    target_refusal_from_state(
        name,
        true,
        env.get("CC_ARCHIVED") == Some("1"),
        env.get("CC_PAUSED") == Some("1"),
        session_is_isolated(name),
    )
}

/// The decision itself, with every lookup already done.
///
/// Split out so the precedence can be pinned by a test that touches no files
/// and no process-global home. That matters here beyond convenience: swapping
/// `AMUX_HOME` under parallel tests is a known source of interleaved reads in
/// this crate (AMUX-4838), so a test that set it to prove a point about
/// reading it would be racing a bug rather than describing one.
pub(crate) fn target_refusal_from_state(
    name: &str,
    registered: bool,
    archived: bool,
    paused: bool,
    isolated: bool,
) -> Option<TargetRefusal> {
    if name.trim().is_empty() {
        return Some(TargetRefusal::NoTarget);
    }
    if !registered {
        return Some(TargetRefusal::Unregistered);
    }
    // ARCHIVED BEFORE PAUSED, and both before ISOLATED, because a lane can be
    // more than one at once and the report should name the most permanent
    // cause. An archived lane that is also paused is not going to be resumed
    // into service by un-pausing it.
    if archived {
        return Some(TargetRefusal::Archived);
    }
    if paused {
        return Some(TargetRefusal::Paused);
    }
    if isolated {
        return Some(TargetRefusal::Isolated);
    }
    None
}

/// Why a lane cannot receive a ROUTED board request, or `None` when it can
/// (AMUX-4653). Returns `(code, message)`.
///
/// Only two checks are answered here, and both are structural facts about the
/// NAME rather than policy. The name is validated before anything builds a path
/// from it, which is the ordering `a_stored_display_name_cannot_escape_the_
/// sessions_dir` pins for the send route and the same hazard here: these paths
/// are built by concatenating the name into `sessions/`.
///
/// EVERYTHING ELSE IS [`cross_group_send_ok`], deliberately, and this function
/// exists in the shape it does because the first cut got that wrong. It
/// hand-rolled lifecycle and isolation and allowed a PAUSED target, reasoning
/// that a card waits where a message cannot. That reasoning contradicted an
/// owner decision the resolver already carries: "ACTIVE WORKERS INTERACT ONLY
/// WITH ACTIVE WORKERS (owner, 2026-09-14 14:32, AMUX-4566). A paused or
/// archived lane is out of the fleet: it does not message, request or route to
/// peers, and no peer reaches it." The resolver's own comment names this exact
/// caller: "the one resolver every peer path shares, so a direct send, a board
/// request callback and reviewer routing all refuse a paused or archived lane
/// the same way."
///
/// It also silently dropped the CROSS-GROUP policy, which `cross_group_send_ok`
/// enforces for every send. A lane with no standing allowance to another group
/// could route a card to them, so the request verb would have been a way around
/// a gate messages cannot pass. Caught live: 7 of 20 stranded-card reports were
/// refused as paused by `amux send` on the same afternoon a routed request to a
/// paused lane succeeded. Two components disagreeing about one fact.
///
/// If allowing a durable card where a message is refused is right, that is an
/// argument to change the ONE resolver, on its own card, not a second resolver
/// quietly disagreeing with it.
pub(crate) fn request_target_refusal(
    requester: &str,
    name: &str,
) -> Option<(&'static str, String)> {
    if !valid_session_name(name) {
        return Some((
            "invalid_lane_name",
            format!("'{name}' is not a valid lane name"),
        ));
    }
    if !env_path(name).exists() {
        return Some((
            "unknown_lane",
            format!("no lane named '{name}' is registered"),
        ));
    }
    cross_group_send_ok(requester, name)
        .err()
        .map(|why| ("peer_interaction_refused", why))
}

/// The lifecycle label for a tmux lane: archived beats paused beats active. ONE function, called by `/api/sessions` (sessions_legacy) and
/// by the peer interaction gate below, so the gate can never disagree with the
/// dashboard about who is active (AMUX-4566).
pub(crate) fn lifecycle_label(archived: bool, paused: bool) -> &'static str {
    if archived {
        "archived"
    } else if paused {
        "paused"
    } else {
        "active"
    }
}

/// A lane's lifecycle from its env file, parsed exactly as `/api/sessions`
/// parses it (`CC_ARCHIVED=1`, `CC_PAUSED=1`).
pub(crate) fn lane_lifecycle(name: &str) -> &'static str {
    let env = parse_env(name);
    lifecycle_label(
        env.get("CC_ARCHIVED") == Some("1"),
        env.get("CC_PAUSED") == Some("1"),
    )
}

/// ACTIVE WORKERS INTERACT ONLY WITH ACTIVE WORKERS (owner, 2026-09-14 14:32,
/// AMUX-4566). A paused or archived lane is out of the fleet: it does not
/// message, request or route to peers, and no peer reaches it. Pure over the
/// two lifecycles so every combination is testable without env files. The
/// owner is not a worker and never passes through here (callers return early
/// for an empty origin).
pub(crate) fn lifecycle_interaction_refusal(
    origin: &str,
    origin_lifecycle: &str,
    target: &str,
    target_lifecycle: &str,
) -> Option<String> {
    if origin_lifecycle != "active" {
        return Some(format!(
            "interaction refused: '{origin}' is {origin_lifecycle}. Only active workers interact \
             with other workers; resume it first (`amux resume {origin}` or the dashboard)."
        ));
    }
    if target_lifecycle != "active" {
        return Some(format!(
            "interaction refused: '{target}' is {target_lifecycle}. Active workers interact only \
             with active workers, so no peer message, request or review reaches a \
             {target_lifecycle} lane. The owner can still send to it from the dashboard, or \
             resume it (`amux resume {target}`)."
        ));
    }
    None
}

/// The card an owner answer names: "Approved (MG-2017): ..." or "Done (ID): ...",
/// the two openings the triage sheet and the card modal send for an approval.
pub(crate) fn approval_card_ref(text: &str) -> Option<String> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^\s*(?:Approved|Done)\s*\(([A-Z][A-Z0-9]{0,9}-[0-9]{1,6})\)\s*:")
            .expect("constant approval opening regex")
    });
    RE.captures(text).map(|c| c[1].to_string())
}

/// The approval text with every owner note on the ask that it does not already
/// quote, or None when nothing is missing. Pure: the caller reads the card.
///
/// MG-2017, 2026-10-10: the approval reached mxp-gs12 as "Approved (MG-2017):
/// May I land 3eed662 ... ? Proceed." while the owner's condition, "it must never
/// delete a Tailspin organization or namespace", sat on the card. The DSAR
/// executor landed without the exclusion (274a2ec1e96). Attaching here, at the
/// one owner send path, covers every client, including a cached dashboard.
pub(crate) fn approval_with_owner_notes(text: &str, card: &str, notes: &[String]) -> Option<(String, usize)> {
    let quoted = |note: &str| {
        let body = note.split_once(": ").map(|(_, b)| b).unwrap_or(note);
        let probe: String = body.chars().take(80).collect();
        !probe.trim().is_empty() && text.contains(probe.trim())
    };
    let missing: Vec<&String> = notes.iter().filter(|n| !quoted(n)).collect();
    if missing.is_empty() {
        return None;
    }
    let mut out = text.trim_end().to_string();
    out.push_str(&format!(
        "\n\nOwner notes on {card} added while this ask waited. They are part of this answer: \
         follow every condition in them, and if one cannot be met, do not proceed and say so on {card}."
    ));
    for n in &missing {
        out.push_str("\n- ");
        out.push_str(n);
    }
    Some((out, missing.len()))
}

/// Read the card an approval names and attach its owner notes (see
/// [`approval_with_owner_notes`]). Logs a WARN when it had to: that is a client
/// that sent an approval without the owner's notes.
pub(super) async fn attach_ask_owner_notes(state: &AppState, worker: &str, text: &str) -> Option<String> {
    let card = approval_card_ref(text)?;
    let lookup = card.clone();
    let row = state
        .store
        .read_async(move |conn| Ok(crate::db::board_store::get_issue(conn, &lookup)?))
        .await
        .ok()
        .flatten()?;
    if row.session.as_deref() != Some(worker) {
        return None;
    }
    let notes = crate::db::board_store::owner_notes_since_ask(row.log.as_deref().unwrap_or(""));
    let (out, n) = approval_with_owner_notes(text, &card, &notes)?;
    tracing::warn!(session = worker, card = %card, n_notes = n, n_considered = notes.len(), measured = true,
        verdict = "approval_owner_notes_attached",
        "an approval of an ask was sent without the owner's notes on it; attached them before delivery");
    Some(out)
}

#[cfg(test)]
pub(super) mod approval_owner_notes_tests {
    use super::{approval_card_ref, approval_with_owner_notes};

    /// MG-2017 verbatim: the bare approval gains the owner's condition, an
    /// approval that already quotes it is left alone, and text that is not an
    /// approval of a card is never touched.
    #[test]
    fn a_bare_approval_gains_the_owners_notes_and_a_quoting_one_does_not() {
        let bare = "Approved (MG-2017): May I land 3eed662 (the DSAR executor on)?. Proceed.";
        assert_eq!(approval_card_ref(bare).as_deref(), Some("MG-2017"));
        assert_eq!(approval_card_ref("Done (MM-84): I have provided it.").as_deref(), Some("MM-84"));
        assert_eq!(approval_card_ref("Declined (MG-2017): no."), None);
        assert_eq!(approval_card_ref("please look at Approved (MG-2017): x"), None);
        let notes = vec!["mxp-gs12@chat: approved only if 3eed662 can never delete Tailspin".to_string()];
        let (out, n) = approval_with_owner_notes(bare, "MG-2017", &notes).expect("notes attached");
        assert_eq!(n, 1);
        assert!(out.starts_with(bare));
        assert!(out.contains("Owner notes on MG-2017") && out.contains("- mxp-gs12@chat: approved only if 3eed662 can never delete Tailspin"), "{out}");
        assert!(out.contains("do not proceed and say so"), "{out}");
        // The dashboard already carried it: nothing to add.
        assert!(approval_with_owner_notes(&out, "MG-2017", &notes).is_none());
        assert!(approval_with_owner_notes(bare, "MG-2017", &[]).is_none());
    }
}

/// The footer telling a recipient they cannot reply to this sender, or None.
///
/// The isolation flag is a PARAMETER, not read here. `session_is_isolated` goes to
/// the filesystem for the lane's env file, so a test written against it would pass
/// or fail depending on which box ran it — the defect AF-529 fixed in google_sa,
/// and the reason that seam exists.
pub(crate) fn no_reply_path_stamp(origin: &str, is_isolated: bool) -> Option<String> {
    if origin.is_empty() || !is_isolated {
        return None;
    }
    Some(format!(
        "\n\n[no reply path: `{origin}` is an isolated (raw-agent) worker. A peer send back to it is REFUSED — it is reachable only by its owner from the dashboard. If this message asks you something, answer via the owner or relay through a lane that is not isolated; do not write a reply you cannot deliver.]"
    ))
}

/// Is `origin` answering an ADMIN worker that wrote to it in the last day?
///
/// The owner, 2026-12-23: an isolated worker may reply to an admin worker, for a
/// day after the admin writes, and start nothing itself. The reply grant
/// (`mention_grants::record_reply`) already lifts the group boundary; this lifts
/// isolation too, for an admin worker that is itself isolated. The admin's own
/// CC_RECEIVE_DENY still wins, and a grant from a worker that is not an admin
/// opens no isolated worker.
pub(crate) fn answers_admin(origin: &str, target: &str) -> bool {
    admin_takes_answer(target, origin)
        && super::super::mention_grants::active_reply(&crate::config::amux_home(), origin, target, now_i64()).is_some()
}

/// Would `admin` accept an answer from `worker`? One rule for the gate above and
/// for what its message promises: an admin that receives nothing must not say
/// "you may answer" and then refuse the answer.
pub(super) fn admin_takes_answer(admin: &str, worker: &str) -> bool {
    !worker.is_empty() && worker != admin && is_admin_worker(admin) && peer_receive_refusal(worker, admin).is_none()
}

/// How an isolated worker answers the admin worker that wrote to it. It has no
/// AMUX_URL or CLI identity, so the line is the whole request.
pub(crate) fn admin_reply_path(origin: &str, name: &str, applies: bool, port: u16) -> Option<String> {
    if origin.is_empty() || origin == name || !applies {
        return None;
    }
    Some(format!(
        "\n\n[reply path: `{origin}` is an admin worker, so you may answer it for the next 24 hours. Reply with:\n  curl -sk -X POST -H 'Content-Type: application/json' -H 'X-Amux-Session: {name}' -d '{{\"text\":\"<your reply>\"}}' https://localhost:{port}/api/sessions/{origin}/send]"
    ))
}

/// How the recipient replies to a paired peer, or None. Given when the two name
/// each other in CC_PEERS and either is isolated: an isolated recipient has no
/// AMUX_URL or CLI identity, so the line is the whole request, naming the
/// recipient as the sender. The flags are parameters for the same reason as
/// [`no_reply_path_stamp`].
pub(crate) fn paired_reply_path(origin: &str, name: &str, paired_and_isolated: bool, port: u16) -> Option<String> {
    if origin.is_empty() || origin == name || !paired_and_isolated {
        return None;
    }
    Some(format!(
        "\n\n[reply path: you and `{origin}` are paired peers (CC_PEERS on both), so a reply is delivered even though one of you is isolated. Reply with:\n  curl -sk -X POST -H 'Content-Type: application/json' -H 'X-Amux-Session: {name}' -d '{{\"text\":\"<your reply>\"}}' https://localhost:{port}/api/sessions/{origin}/send]"
    ))
}

/// The name a lane's env file is under. A renamed worker keeps sending as its
/// old name until it restarts (its `$AMUX_SESSION` is the old one), and the
/// env file moved with the rename, so a lookup by the old name read no groups
/// and no peers: mxp-contosolabs, renamed contosolabs-tenant, was refused
/// `[{}] -> mixpeek-security [{"admin","ops"}]` while both were in `admin`
/// (2026-12-23). A name with no env file resolves through the rename journal,
/// the lookup that already lets the old name peek and report
/// (`renamed_target`, `reports_as_its_old_name`).
pub(crate) fn canonical_lane(lane: &str) -> String {
    if lane.is_empty() || env_path(lane).exists() {
        return lane.to_string();
    }
    canonical_lane_with(lane, || {
        let conn = rusqlite::Connection::open_with_flags(store_db_path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        crate::db::attach_history_readonly(&conn, std::path::Path::new(&store_db_path()));
        rename_successors(&conn, &|n: &str| env_path(n).exists()).remove(lane)
    })
}

/// Every old name a renamed worker had, to its name today: one read of the rename journal for
/// a caller that has hundreds of names to place ([`canonical_lane`] opens the store per name).
pub(crate) fn renamed_lanes() -> std::collections::BTreeMap<String, String> {
    rusqlite::Connection::open_with_flags(store_db_path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map(|conn| rename_successors(&conn, &|n: &str| env_path(n).exists()))
        .unwrap_or_default()
}

/// [`canonical_lane`] for a name with no env file, given the alias lookup.
pub(super) fn canonical_lane_with(lane: &str, resolve: impl FnOnce() -> Option<String>) -> String {
    match resolve() {
        Some(name) if !name.is_empty() && name != lane => {
            tracing::info!(alias = lane, name = %name, verdict = "lane_alias_resolved", measured = true, n_considered = 1,
                "a renamed worker's old name was read as its current one for groups and peers");
            name
        }
        _ => lane.to_string(),
    }
}

/// A lane's groups, from `CC_TAGS` in its env file.
pub(crate) fn lane_groups(lane: &str) -> std::collections::BTreeSet<String> {
    parse_env(&canonical_lane(lane))
        .get("CC_TAGS")
        .map(|v| {
            v.split(',')
                .map(|t| t.trim().trim_matches('"').to_lowercase())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// A lane's explicit peers from `CC_PEERS` in its env file.
pub(crate) fn lane_peers(lane: &str) -> std::collections::BTreeSet<String> {
    parse_env(&canonical_lane(lane))
        .get("CC_PEERS")
        .map(|v| {
            v.split(',')
                .map(|t| t.trim().trim_matches('"').to_lowercase())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// True if both lanes name each other in `CC_PEERS` (bilateral).
/// Neither side can unilaterally open a channel to the other.
pub(crate) fn bilateral_peers(a: &str, b: &str) -> bool {
    let (a, b) = (canonical_lane(a), canonical_lane(b));
    let ap = lane_peers(&a);
    if !ap.contains(&b.to_lowercase()) {
        return false;
    }
    let bp = lane_peers(&b);
    bp.contains(&a.to_lowercase())
}

/// Why a worker-to-worker send is allowed, or `Err(reason)` if it is not.
///
/// Worker-origin input stays inside a shared group. Owner input remains direct.
/// Legacy open receivers, wildcards, reply history and grants cannot widen this.
pub(crate) fn cross_group_send_ok(origin: &str, target: &str) -> Result<&'static str, String> {
    if origin.is_empty() || origin == target {
        return Ok("self-or-human");
    }
    // LIFECYCLE (AMUX-4566), in the one resolver every peer path shares, so a
    // direct send, a board request callback and reviewer routing all refuse a
    // paused or archived lane the same way.
    if let Some(why) = lifecycle_interaction_refusal(
        origin,
        lane_lifecycle(origin),
        target,
        lane_lifecycle(target),
    ) {
        return Err(why);
    }
    cross_group_policy_ok(origin, target)
}

/// [`cross_group_send_ok`] without its lifecycle half: isolation and the group
/// policy only. For a send the lifecycle gate has already decided to HOLD for a
/// paused or stopped target (AMUX-5237); every other caller wants the full
/// resolver.
/// A receiver's explicit group exclusion wins over open defaults, reply
/// exemptions and sender allowances. Owner input and self input remain direct.
pub(crate) fn peer_receive_refusal(origin: &str, target: &str) -> Option<String> {
    if origin.is_empty() || origin == target { return None; }
    let denied = scoped_setting_in(&crate::config::amux_home(), target, "CC_RECEIVE_DENY")?;
    let groups = lane_groups(origin);
    let hit = denied.split(',').map(|g| g.trim().trim_matches(['\'', '"']).to_lowercase())
        .find(|g| g == "*" || groups.contains(g))?;
    tracing::warn!(origin, target, group = %hit, verdict = "peer_receive_denied",
        measured = true, n_considered = 1, "receiver policy refused worker input");
    Some(format!("peer receive policy refused: {target} excludes input from group {hit}. \
        For harness bugs, append the evidence to frustrations.md in the Amux repository and \
        link an amux-frustrations card. Do not retry or reroute reports to another harness \
        worker. Owner input is still permitted."))
}

/// The owner @-mentioned `target` in a message to `origin` (api/mention_grants.rs).
pub(crate) fn owner_mention_grant_allows(origin: &str, target: &str) -> bool {
    let Some(g) = super::super::mention_grants::active(&crate::config::amux_home(), origin, target, now_f64() as i64) else {
        return false;
    };
    tracing::info!(origin, target, expires = g.expires, verdict = "owner_mention_grant_used", measured = true,
        n_considered = 1, "worker input allowed outside a shared group: the owner @-mentioned this worker");
    true
}

pub(crate) fn peer_input_refusal(origin: &str, target: &str) -> Option<PeerInputRefusal> {
    // A sidecar has its worker's reach, no more and no less (owner, 2026-12-18).
    if let Some(p) = super::super::sidecars::parent(origin) {
        return if p == target { None } else { peer_input_refusal(&p, target) };
    }
    if speaks_for_owner(origin) || super::super::directive::delivering(origin, target) { return None; }
    if let Some(reason) = peer_receive_refusal(origin, target) {
        return Some(PeerInputRefusal { code: "peer_receive_denied", reason });
    }
    if owner_mention_grant_allows(origin, target) {
        return None;
    }
    // GitHub #528: `target` wrote to `origin` across a group boundary, so
    // `origin` may answer it (one way, REPLY_TTL_SECS). Quiet when a roster asks.
    if let Some(g) = super::super::mention_grants::active_reply(&crate::config::amux_home(), origin, target, now_f64() as i64) {
        if !super::super::worker_messaging::quiet() {
            tracing::info!(origin, target, expires = g.expires, verdict = "reply_grant_used", measured = true,
                n_considered = 1, "worker input allowed outside a shared group: an answer to a message the target sent");
        }
        return None;
    }
    // CC_PEERS (09baa60a2): when both lanes name each other the group boundary
    // does not apply. This sits after the receiver's explicit CC_RECEIVE_DENY,
    // which stays the strongest rule, and before the shared-group check, which
    // a bilateral pair by definition may not satisfy. send_post runs this gate
    // BEFORE cross_group_policy_ok, so a bypass placed only there never ran.
    if bilateral_peers(origin, target) {
        tracing::info!(origin, target, verdict = "bilateral_peers_allowed", measured = true,
            n_considered = 1, "worker input allowed outside a shared group: both lanes name each other in CC_PEERS");
        return None;
    }
    let target_groups = lane_groups(target);
    let home = crate::config::amux_home();
    // Governance PR 11: the owner can widen a worker's reach with
    // AMUX_CAP_MESSAGE (workers or `group:<name>`), owner-only to set.
    if let Some(grant) = super::super::capabilities::message_granted(&home, origin, target, &target_groups) {
        tracing::info!(origin, target, grant = %grant, verdict = "message_capability_allowed", measured = true,
            n_considered = 1, "worker input allowed outside a shared group: an owner-set message capability");
        return None;
    }
    let open = super::super::worker_messaging::open_inbound_groups(&home, &target_groups);
    worker_group_refusal(origin, target, &lane_groups(origin), &target_groups, &open)
}

/// Raise the owner's grant ask for a message a worker actually SENT and the
/// group boundary refused. Called where input is sent or queued, never from
/// `peer_input_refusal` itself: that check also filters every worker's view of
/// its reachable peers and re-checks queued input each tick, and asking there
/// counted 13,476 asks in the first 72 s after 7981dd0fd (2026-11-16).
pub(crate) fn ask_owner_for_refused_message(origin: &str, target: &str, refusal: &PeerInputRefusal) {
    if refusal.code == "worker_group_boundary" {
        super::super::capabilities::existing_refusal(&crate::config::amux_home(), origin, "message", &format!("worker {target}"), target);
    }
}

/// AF-1621 (2026-12-05): an admin-group worker messages any worker, but the
/// answer back crosses the same group boundary the other way and is refused.
/// mixpeek-studio, mxp-tailspin and mxp-canvas-apps each answered
/// mixpeek-meta-worker's 18:00Z sweep at 18:47Z; every answer was refused and
/// sat on its own screen until meta read the panes three hours later.
///
/// The refused text stays refused. The admin worker is told, in a fixed
/// sentence with none of the sender's words, that the sender tried and where to
/// read it. An admin worker already reads any pane with owner reach, so the
/// notice adds no information it could not reach; it only says when to look.
/// One notice per sender and target per hour.
pub(crate) fn refused_reply_notice(
    origin: &str, target: &str, code: &str,
    origin_groups: &std::collections::BTreeSet<String>,
    target_groups: &std::collections::BTreeSet<String>,
    at_unix: i64,
) -> Option<(String, String)> {
    if code != "worker_group_boundary" || origin.is_empty() || origin == target
        || !target_groups.contains(ADMIN_GROUP) || origin_groups.contains(ADMIN_GROUP)
    {
        return None;
    }
    let when = chrono::DateTime::from_timestamp(at_unix, 0)
        .map(|t| t.format("%H:%MZ").to_string())
        .unwrap_or_default();
    let text = format!(
        "[amux] {origin} tried to message you at {when}, and the worker group boundary refused it \
         (you share no group). Its words were not delivered. You have owner reach: read its pane \
         with `amux peek {origin}` and answer it there. (verdict=admin_reply_refused)"
    );
    Some((text, format!("admin-reply-refused-{origin}-{target}-{}", at_unix / 3600)))
}

#[cfg(test)]
pub(super) mod reply_grant_tests {
    use super::*;

    /// GitHub #528, through the real boundary check: a worker outside a sender's
    /// groups may answer it after the sender's message, and only it.
    #[test]
    fn a_worker_may_answer_a_message_from_outside_its_groups_and_start_nothing_new() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        for (n, g) in [("coord", "admin"), ("studio", "plg"), ("other", "gtm")] {
            std::fs::write(home.path().join("sessions").join(format!("{n}.env")), format!("CC_DIR=\"/tmp\"\nCC_TAGS=\"{g}\"\n")).unwrap();
        }
        assert_eq!(peer_input_refusal("studio", "coord").map(|r| r.code), Some("worker_group_boundary"),
            "before any message, the answer is refused, as today");
        super::super::super::mention_grants::record_reply(home.path(), "studio", "coord", now_f64() as i64);
        assert!(peer_input_refusal("studio", "coord").is_none(), "the answer now goes through");
        assert_eq!(peer_input_refusal("studio", "other").map(|r| r.code), Some("worker_group_boundary"),
            "no one else is opened");
        assert_eq!(peer_input_refusal("other", "studio").map(|r| r.code), Some("worker_group_boundary"));
    }
}

#[cfg(test)]
pub(super) mod admin_reply_notice_tests {
    use super::refused_reply_notice;
    fn g(xs: &[&str]) -> std::collections::BTreeSet<String> { xs.iter().map(|x| x.to_string()).collect() }

    #[test]
    fn a_refused_answer_to_an_admin_worker_names_the_sender_and_never_its_words() {
        let (text, key) = refused_reply_notice("mixpeek-studio", "mixpeek-meta-worker", "worker_group_boundary",
            &g(&["plg"]), &g(&["admin", "infra"]), 1_796_496_420).expect("admin target is told");
        assert!(text.contains("mixpeek-studio tried to message you at 18:47Z"), "{text}");
        assert!(text.contains("amux peek mixpeek-studio") && text.contains("verdict=admin_reply_refused"), "{text}");
        assert_eq!(key, format!("admin-reply-refused-mixpeek-studio-mixpeek-meta-worker-{}", 1_796_496_420 / 3600));
        let (_, same_hour) = refused_reply_notice("mixpeek-studio", "mixpeek-meta-worker", "worker_group_boundary",
            &g(&["plg"]), &g(&["admin"]), 1_796_496_420 + 60).unwrap();
        assert_eq!(key, same_hour, "a second try in the same hour is the same notice");
    }

    #[test]
    fn nobody_else_is_told() {
        let (plg, admin, ops) = (g(&["plg"]), g(&["admin"]), g(&["ops"]));
        assert!(refused_reply_notice("a", "b", "worker_group_boundary", &plg, &ops, 0).is_none(), "target not admin");
        assert!(refused_reply_notice("a", "b", "peer_receive_denied", &plg, &admin, 0).is_none(), "the receiver's own deny stays silent");
        assert!(refused_reply_notice("", "b", "worker_group_boundary", &plg, &admin, 0).is_none(), "no origin");
        assert!(refused_reply_notice("a", "b", "worker_group_boundary", &admin, &admin, 0).is_none(), "an admin sender is never refused this way");
    }
}

/// Queue producers use an empty sender for system input and "owner" for saved
/// owner rules. Internal producer names are explicit; a retired worker without
/// an env file cannot turn its pending message into owner input.
pub(crate) fn queued_peer_input_refusal(sender: &str, target: &str) -> Option<PeerInputRefusal> {
    if sender.is_empty() || sender == "owner" || sender.starts_with("harness:") || sender == "browser-reaper" { return None; }
    if speaks_for_owner(sender) { return None; }
    peer_input_refusal(sender, target)
}

pub(crate) fn cross_group_policy_ok(origin: &str, target: &str) -> Result<&'static str, String> {
    if origin.is_empty() || origin == target {
        return Ok("self-or-human");
    }
    if let Some(p) = super::super::sidecars::parent(origin) {
        return if p == target { Ok("own-sidecar") } else { cross_group_policy_ok(&p, target) };
    }
    if chat_speaks_for_owner(origin) {
        return Ok("chat-for-owner");
    }
    if speaks_for_owner(origin) {
        return Ok("admin-group");
    }
    if bilateral_peers(origin, target) {
        // A bilateral pair bypasses isolation and the group check, but the
        // receiver's explicit CC_RECEIVE_DENY still wins, the same order
        // peer_input_refusal applies.
        if let Some(reason) = peer_receive_refusal(origin, target) {
            return Err(reason);
        }
        return Ok("bilateral-peers");
    }
    if session_is_isolated(target) && answers_admin(origin, target) {
        return Ok("admin-reply");
    }
    // ISOLATED TARGET (AMUX-3232): a raw agent is not a peer/relay target. The
    // OWNER (empty origin) already returned above, so this refuses ONLY a PEER
    // send; owner peek/send from the dashboard is untouched. The refusal names
    // "isolated" so a sweep of the request log / send.cross_group_refused events
    // can find it (the two-fixes rule: the exclusion is greppable, not silent).
    if session_is_isolated(target) {
        return Err(format!(
            "send refused: '{target}' is an isolated (raw-agent) worker with the amux harness \
             stripped. It is not a peer or relay target and is reachable only by the owner from \
             the dashboard. This applies only to sends carrying a worker origin; a human send is \
             never restricted."
        ));
    }
    if let Some(refusal) = peer_input_refusal(origin, target) { return Err(refusal.reason); }
    Ok("same-group")
}

/// Effective fleet worker messaging policy; legacy overrides cannot widen it.
pub(super) async fn get_cross_group_config() -> Response {
    let open = super::super::worker_messaging::all_open_inbound_groups(&crate::config::amux_home());
    j200(json!({"default_allow":"", "enabled":false, "gate_enforcing":true,
        "editable":false, "policy":"shared-group-only", "measured":true, "n_considered":1,
        "open_inbound_groups": open, "open_inbound_key": super::super::worker_messaging::OPEN_INBOUND_KEY,
        "note": WORKER_MESSAGING_POLICY}))
}

/// PUT /api/config/cross-group — set the fleet-wide default.
///
/// OWNER ONLY, the same rule `/api/scope` applies to its global layer: a session
/// that could write this could grant ITSELF and every peer a standing
/// cross-group channel, which is the escalation the scope policy exists to stop.
/// A request carrying no worker origin is the dashboard.
pub(super) async fn put_cross_group_config(headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    if ["x-amux-session", "x-amux-worker"].iter().any(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
    }) && admin_origin(&headers, "cross_group_default").is_none() {
        return jresp(
            StatusCode::FORBIDDEN,
            json!({
                "error": "a worker may not set the fleet-wide cross-group default",
                "why": "this grants EVERY lane a standing allowance, so a session writing it \
                        would be granting itself and its peers new capability. Same rule \
                        /api/scope applies to the global layer.",
                "how": "set it from the dashboard, or per worker via PATCH /api/sessions/{name}/config",
            }),
        );
    }
    let b = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let allow = b
        .get("allow")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !allow.is_empty() {
        return jresp(StatusCode::FORBIDDEN, json!({"ok":false,"code":"worker_group_boundary",
            "error":"Workers may message only workers in a shared group. Use direct owner input for an outside-group instruction."}));
    }
    let home = crate::config::amux_home();
    let f = home.join("amux.env");
    let mut cfg = EnvFile::load(&f);
    cfg.set("CC_SEND_ALLOW", &allow);
    if cfg.write(&f).is_err() {
        return jresp(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "could not write amux.env"}),
        );
    }
    tracing::warn!(
        default_allow = %allow,
        "config: FLEET-WIDE cross-group default changed (global CC_SEND_ALLOW)"
    );
    j200(json!({"ok":true,"default_allow":"","enabled":false,"gate_enforcing":true,
        "editable":false,"policy":"shared-group-only",
        "message":"Legacy override cleared. Worker messaging remains restricted to shared groups."}))
}

/// GET /api/config/board-drain — the fleet-wide backlog -> To Do default.
///
/// Absence means ON. That is the product default, so a fresh install and an
/// old install with no override agree. Worker and group scope may still opt a
/// lane out through the ordinary configuration resolver.
pub(super) async fn get_board_drain_config() -> Response {
    let home = crate::config::amux_home();
    let key = crate::runtime_jobs::board_drive::DISPATCH_BACKLOG_KEY;
    let configured = EnvFile::load(&home.join("amux.env"))
        .get(key)
        .map(|v| v.trim().trim_matches('"').to_string());
    let enabled = configured
        .as_deref()
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
        .unwrap_or(true);
    j200(json!({
        "enabled": enabled,
        "configured": configured,
        "default_when_unset": true,
        "note": "worker and group configuration may explicitly opt individual lanes out",
    }))
}

/// PUT /api/config/board-drain — set the all-worker backlog-drain default.
/// Owner-only for the same reason as the cross-group fleet setting: a worker
/// may tune its own lane, but may not rewrite every peer's automation policy.
pub(super) async fn put_board_drain_config(headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    if ["x-amux-session", "x-amux-worker"].iter().any(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
    }) && admin_origin(&headers, "board_drain_default").is_none() {
        return jresp(
            StatusCode::FORBIDDEN,
            json!({
                "error": "a worker may not set the fleet-wide board-drain default",
                "how": "set it from dashboard Settings, or use the worker's Configurations tab for one lane",
            }),
        );
    }
    let b = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let Some(enabled) = b.get("enabled").and_then(Value::as_bool) else {
        return jresp(
            StatusCode::BAD_REQUEST,
            json!({"error": "enabled must be a boolean"}),
        );
    };
    let home = crate::config::amux_home();
    let path = home.join("amux.env");
    let key = crate::runtime_jobs::board_drive::DISPATCH_BACKLOG_KEY;
    let mut cfg = EnvFile::load(&path);
    cfg.set(key, if enabled { "1" } else { "0" });
    if cfg.write(&path).is_err() {
        return jresp(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "could not write amux.env"}),
        );
    }
    tracing::warn!(enabled, "config: fleet-wide backlog drain default changed");
    j200(json!({
        "ok": true,
        "enabled": enabled,
        "message": if enabled {
            "all workers will drain eligible backlog by default"
        } else {
            "workers will not drain backlog unless a group or worker override enables it"
        },
    }))
}

/// The message id a send answers with (The owner 2026-08-11: "we should have all
/// messages with an idempotent id"). DERIVED from the caller's msg_id when
/// one is supplied — not stored — so the original send and every deduped
/// retry of it answer the SAME id with no lookup and no row to expire.
/// Without a msg_id there is nothing to be idempotent against; the
/// timestamp form at least remains unique.
pub(super) fn send_response_id(name: &str, msg_id: &str) -> String {
    if msg_id.is_empty() {
        format!("msg-{}-{}", name, (now_f64() * 1000.0) as i64)
    } else {
        format!("msg-{name}-{msg_id}")
    }
}

/// `send` reached from the MODERN route (`POST /api/workers/{id}/send`) rather
/// than through `session_verb_handler`.
///
/// An ALIAS, in the same sense as the DELETE-on-the-resource spelling above: it
/// calls `send_post`, the same function the catch-all reaches, so the two
/// spellings cannot drift. The origin stamp (AMUX-1768), cross-group scoping,
/// msg_id idempotency, board capture and the delivery verdict stay in exactly
/// one place.
///
/// The only thing repeated here is the existence gate the dispatcher applies to
/// every verb before it dispatches. The modern route does not pass through that
/// dispatcher, and a send to a name with no env file must not reach `send_text`
/// — `send_post` addresses the session by NAME (env file, meta.json, tmux), so
/// without one it would have nothing to deliver to and no place to record it.
pub(crate) async fn send_verb(
    state: &AppState,
    name: &str,
    headers: &HeaderMap,
    body: &Value,
) -> Response {
    // NAME FIRST, THEN EXISTENCE — the order `start_block_reason` uses, and
    // here it is load-bearing rather than tidy. This route resolves its target
    // from the STORE, and a stored `display_name` is only checked for
    // emptiness when the worker is created, so a value carrying `/` can reach
    // this function in a way the dispatcher's single URL path segment could
    // not. Checking existence first would `stat` outside `sessions/`, and a
    // `/compact` send goes on to `create_dir_all` under
    // `transcripts_dir().join(name)` before anything validates the name.
    if !valid_session_name(name) {
        return jresp(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid session name", "name": name}),
        );
    }
    if !env_path(name).exists() {
        return jresp(
            StatusCode::NOT_FOUND,
            json!({"error": format!("session '{name}' not found")}),
        );
    }
    send_post_detached(state, name, headers, body).await
}

/// A peer send HELD for the target's resume instead of refused (AMUX-5237).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerHold {
    /// `paused` or `not-running`: the same reason slugs `lane_block_reason`
    /// uses, so the queued row and the send response agree about why.
    pub(crate) reason: &'static str,
    /// Unix seconds the lane was paused, when amux recorded it (`paused_at` in
    /// the session meta, written by `set_legacy_paused`). `None` means NOT
    /// RECORDED: lanes paused before this shipped, and every stopped lane.
    pub(crate) since: Option<i64>,
}

/// Kill switch for queueing a peer send to a paused or stopped lane. Resolved
/// on the TARGET lane (worker > group > global, process env wins), default ON.
/// Off restores the AMUX-4566 refusal for that lane.
pub(crate) const PAUSED_SEND_QUEUE_KEY: &str = "AMUX_SEND_QUEUE_FOR_PAUSED";

pub(crate) fn paused_send_queue_enabled_in(
    home: &std::path::Path,
    target: &str,
    process: Option<&str>,
) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
    }
    if let Some(v) = process.filter(|v| !v.trim().is_empty()) {
        return !is_off(v);
    }
    scoped_setting_in(home, target, PAUSED_SEND_QUEUE_KEY)
        .as_deref()
        .map(|v| !is_off(v))
        .unwrap_or(true)
}

/// What the lifecycle gate does with a PEER send, with every lookup done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerLifecycle {
    Pass,
    /// Queue it for delivery when the lane resumes; the reason slug.
    Hold(&'static str),
    /// The AMUX-4566 refusal (sender not active, target archived or
    /// review-held, or queueing switched off for a paused target).
    RefuseLifecycle,
    /// The 2026-09-15 stopped-lane refusal, kept when queueing is off.
    RefuseStopped,
}

/// The decision, pure. `target_running` is only consulted for an ACTIVE
/// target, which is the only case the live probe is run for.
///
/// WHY PAUSED AND STOPPED NOW QUEUE (AMUX-5237). mixpeek-general sent follow-ups
/// to mixpeek-observability and backend, both paused, got "is not running",
/// and dropped the work: a refusal tells the sender "no" without telling it the
/// work is still its own. A paused lane is resumed routinely, and the steering
/// queue already holds a `paused` row until resume (`block_reason_explain`), so
/// the message is kept and the sender is told, in the same response, that it
/// owns the outcome meanwhile. Automated producers are still refused at the
/// chokepoint (the AMUX-4574 flood of callbacks into paused lanes), because
/// the hold passes an EMPTY guard only for a verified peer's own words.
///
/// What still refuses, unchanged: a sender that is not active, an archived
/// target (nothing wakes it), a review-held target (a human decision is
/// pending), and isolated targets (checked before this, a separate fix).
pub(crate) fn peer_lifecycle_verdict(
    origin_lifecycle: &str,
    target_lifecycle: &str,
    target_running: bool,
    queue_enabled: bool,
) -> PeerLifecycle {
    if origin_lifecycle != "active" {
        return PeerLifecycle::RefuseLifecycle;
    }
    match target_lifecycle {
        "active" if target_running => PeerLifecycle::Pass,
        "active" if queue_enabled => PeerLifecycle::Hold("not-running"),
        "active" => PeerLifecycle::RefuseStopped,
        "paused" if queue_enabled => PeerLifecycle::Hold("paused"),
        _ => PeerLifecycle::RefuseLifecycle,
    }
}

/// A paused worker's scripts keep running, and what they send the worker is
/// about its own work: deploy alerts, a check that failed. That was refused as
/// automation, so the content was dropped and a sender that keeps a note until
/// it goes retried it every minute: 17,488 refusals in a day, 63 distinct
/// notes, 85% of the error log (velocity audit 2026-12-18, B5).
pub(super) fn own_note_hold(name: &str, headers: &HeaderMap) -> Option<PeerHold> {
    let own = super::super::org::local_member_actor(headers).is_none() && hdr_worker(headers).trim() == name;
    (own && lane_lifecycle(name) == "paused"
        && paused_send_queue_enabled_in(&home(), name, crate::environment::process(PAUSED_SEND_QUEUE_KEY).as_deref()))
    .then(|| PeerHold { reason: "paused", since: Some(meta_i64(&load_meta(name), "paused_at")).filter(|t| *t > 0) })
}

/// How much of its own notes a paused worker is handed on resume.
pub(super) const OWN_NOTES_MAX_CHARS: usize = 24_000;
pub(super) const OWN_NOTES_FULL: &str = "\n\n---\n\n[amux] More notes came while you were paused and were not kept here. Check the schedules that sent these.";

pub(super) const OWN_NOTES_FULL_REFUSAL: &str = "target is paused and already holds as many of its own notes as it can take on resume; \
this one was not kept. Keep it and send it again once the worker is resumed.";

/// What became of a paused worker's note to itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OwnNote { Held, AlreadyHeld, Full }

/// Keep a paused worker's note to itself in ONE row per pause, so resuming
/// costs one turn and not one per note (AMUX-4574 refused automation here after
/// 48 callbacks landed at once).
pub(super) async fn hold_own_note(state: &AppState, name: &str, text: &str, hold: &PeerHold) -> anyhow::Result<(String, OwnNote)> {
    use rusqlite::OptionalExtension;
    // One note at a time: queueing a stable id that is already waiting replaces its text, so a
    // second first note would overwrite the first.
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let base = format!("own-notes:{name}:{}", hold.since.unwrap_or(0));
    let note = text.trim().to_string();
    // The row this pause's notes already wait in, if there is one.
    let (row, text) = (base.clone(), note.clone());
    let found = std::sync::Arc::new(std::sync::Mutex::new(None::<(String, OwnNote)>));
    let found_w = found.clone();
    state.store.write_async(move |conn| {
        ensure_fleet_tables(conn)?;
        let held: Option<(String, String)> = conn
            .query_row("SELECT id, text FROM steering_queue WHERE id=?1 OR substr(id,1,length(?1)+1)=?1||':' ORDER BY queued_at DESC LIMIT 1",
                [&row], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((id, held)) = held else { return Ok(crate::db::WriteOutcome { applied: false, events: vec![] }) };
        let (fate, more) = if held.split("\n\n---\n\n").any(|n| n == text) {
            (OwnNote::AlreadyHeld, None)
        } else if held.ends_with(OWN_NOTES_FULL) {
            (OwnNote::Full, None)
        } else if held.chars().count() + text.chars().count() > OWN_NOTES_MAX_CHARS {
            (OwnNote::Full, Some(OWN_NOTES_FULL.to_string()))
        } else {
            (OwnNote::Held, Some(format!("\n\n---\n\n{text}")))
        };
        if let Some(more) = &more {
            conn.execute("UPDATE steering_queue SET text=text||?1 WHERE id=?2", rusqlite::params![more, id])?;
        }
        if let Ok(mut f) = found_w.lock() { *f = Some((id, fate)); }
        Ok(crate::db::WriteOutcome { applied: more.is_some(), events: vec![] })
    }).await?;
    let found = found.lock().map(|f| f.clone()).map_err(|_| anyhow::anyhow!("the note's outcome could not be read"))?;
    let (id, fate) = match found {
        Some(f) => f,
        // The first of this pause goes through the queue's chokepoint, with its refusals. An empty
        // guard: a deliberate message of the worker's own, not amux automation.
        None => {
            let queue = |id: String| {
                let note = note.clone();
                async move {
                    steer_enqueue_precond_with_id(&state.store, name, &note, "", name, None, Some(&id)).await
                        .map_err(|why| anyhow::anyhow!("not queued: {why}"))
                }
            };
            let mut queued = queue(base.clone()).await?;
            // Sent by hand during this same pause: a new note is a new row.
            if queued.disposition == StableEnqueueDisposition::AlreadyDelivered {
                queued = queue(format!("{base}:{}", chrono::Utc::now().timestamp_micros())).await?;
            }
            (queued.id, OwnNote::Held)
        }
    };
    match fate {
        OwnNote::Held => tracing::info!(session = name, queue_id = %id, measured = true, n_considered = 1, verdict = "own_note_held_for_resume",
            "a paused worker's own script reported to it; kept in one row for its resume"),
        OwnNote::Full => tracing::warn!(session = name, queue_id = %id, max_chars = OWN_NOTES_MAX_CHARS, measured = true, n_considered = 1,
            verdict = "own_note_refused_full", "a paused worker's held notes are full; this one was refused, not kept"),
        OwnNote::AlreadyHeld => {}
    }
    Ok((id, fate))
}

/// The sentence a held send answers with. Starts with "queued" on purpose:
/// `submission_verdict` and the history row read that prefix as a deferred
/// delivery, which is exactly what this is.
pub(crate) fn held_send_message(name: &str, hold: &PeerHold) -> String {
    let since = hold
        .since
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let state = match (hold.reason, since) {
        ("paused", Some(t)) => format!("'{name}' is paused since {t}"),
        ("paused", None) => format!("'{name}' is paused (pause time not recorded)"),
        (_, _) => format!("'{name}' is stopped (not running; stop time not recorded)"),
    };
    let when = if hold.reason == "paused" {
        format!("when the owner resumes it (amux resume {name})")
    } else {
        "when the worker is started".to_string()
    };
    format!(
        "queued, not delivered: {state}. It delivers {when}, and nothing forces it through \
         before then. You own the outcome meanwhile: do the work yourself or route it \
         elsewhere rather than waiting on this lane."
    )
}

/// Isolation is a reachability boundary for both direct and queued peer
/// messages. Check before recording history/dedupe/queue state, independently
/// of the configurable group policy. Authenticated dashboard members remain
/// human owners; the scope guard has already checked their resource access.
/// AMUX-4566 on the send path, BEFORE the group gate: a group refusal mints a
/// single-use cross-group approval grant, and no grant can make a paused or
/// archived lane a peer, so this answer must never reach that branch.
///
/// `Ok(None)` passes, `Ok(Some(hold))` queues for resume (AMUX-5237),
/// `Err(response)` refuses.
pub(super) async fn lifecycle_peer_gate(
    state: &AppState,
    name: &str,
    headers: &HeaderMap,
    text: &str,
) -> Result<Option<PeerHold>, Response> {
    let origin: String = hdr_worker(headers).trim().chars().take(64).collect();
    if super::super::org::local_member_actor(headers).is_some() || origin.is_empty() || origin == name {
        return Ok(None);
    }
    let (origin_lc, target_lc) = (lane_lifecycle(&origin), lane_lifecycle(name));
    // The live probe only for an active target: a paused lane is stopped by
    // construction, and the probe is the one expensive read here.
    let running = origin_lc != "active" || target_lc != "active" || is_running(name).await;
    let queue_enabled = paused_send_queue_enabled_in(
        &home(),
        name,
        crate::environment::process(PAUSED_SEND_QUEUE_KEY).as_deref(),
    );
    match peer_lifecycle_verdict(origin_lc, target_lc, running, queue_enabled) {
        PeerLifecycle::Pass => Ok(None),
        PeerLifecycle::Hold(reason) => {
            let since = (reason == "paused")
                .then(|| meta_i64(&load_meta(name), "paused_at"))
                .filter(|t| *t > 0);
            tracing::info!(origin = %origin, target = %name, reason,
                paused_since = since.unwrap_or(0), verdict = "peer_send_held_for_resume",
                measured = true, n_considered = 1,
                "peer send to a {reason} lane queued for resume; the sender owns the outcome");
            Ok(Some(PeerHold { reason, since }))
        }
        PeerLifecycle::RefuseLifecycle => {
            // #574: a paused worker's kept schedules retry what was refused.
            // The first is refused and recorded; the same message again during
            // the same pause gets one plain answer that it is already recorded,
            // so the script stops (2,265 refusals a day from one paused worker).
            if origin_lc != "active" {
                let since = meta_i64(&load_meta(&origin), "paused_at");
                if let Some((first, repeats)) = refused_send_seen(&origin, name, since, text, now_i64()) {
                    tracing::info!(origin = %origin, target = %name, origin_lifecycle = origin_lc, first_refused_at = first,
                        repeats, measured = true, n_considered = 1, verdict = "inactive_sender_repeat_already_recorded",
                        "a not-active worker resent a refused message; answered already recorded");
                    return Err(j200(json!({
                        "ok": true, "submitted": false, "delivered": false, "already_recorded": true,
                        "first_refused_at": first, "origin_lifecycle": origin_lc, "target_lifecycle": target_lc,
                        "code": "sender_not_active_already_recorded",
                        "message": format!(
                            "already recorded, not delivered: '{origin}' is {origin_lc}, and this same message to \
                             '{name}' was refused at {first}. Sending it again changes nothing while '{origin}' is \
                             {origin_lc}."
                        ),
                    })));
                }
            }
            let reason = lifecycle_interaction_refusal(&origin, origin_lc, name, target_lc)
                .unwrap_or_else(|| {
                    format!(
                        "interaction refused: '{name}' is {target_lc} and queueing for it is \
                         switched off ({PAUSED_SEND_QUEUE_KEY}=0)."
                    )
                });
            tracing::warn!(origin = %origin, target = %name, origin_lifecycle = origin_lc,
                target_lifecycle = target_lc, verdict = "lifecycle_refused", "{reason}");
            emit_event(
                state,
                name,
                "send.lifecycle_refused",
                Some(json!({"origin": origin, "target": name,
                            "origin_lifecycle": origin_lc, "target_lifecycle": target_lc})),
                None,
                "lifecycle",
            )
            .await;
            Err(jresp(
                StatusCode::CONFLICT,
                json!({
                    "ok": false, "error": reason, "blocked": "lifecycle", "code": "lifecycle_not_active",
                    "origin_lifecycle": origin_lc, "target_lifecycle": target_lc,
                    "what_to_do": "Only active workers interact. Resume the paused lane (amux resume <name>) or ask the owner; no approval grant changes this.",
                }),
            ))
        }
        // STOPPED is a THIRD state `lane_lifecycle` cannot see (owner,
        // 2026-09-15): it reads only CC_ARCHIVED/CC_PAUSED from the env file,
        // so a lane that crashed or was killed outside amux still reads
        // "active". Reached only with queueing switched off; otherwise the
        // send is held above.
        PeerLifecycle::RefuseStopped => {
            tracing::warn!(origin = %origin, target = %name, verdict = "stopped_refused",
                "interaction refused: '{name}' is not running");
            emit_event(
                state,
                name,
                "send.stopped_refused",
                Some(json!({"origin": origin, "target": name})),
                None,
                "lifecycle",
            )
            .await;
            Err(jresp(
                StatusCode::CONFLICT,
                json!({
                    "ok": false,
                    "error": format!(
                        "interaction refused: '{name}' is not running (no live worker process), so no \
                         peer message reaches it."
                    ),
                    "blocked": "lifecycle", "code": "target_not_running",
                    "what_to_do": "Start or resume the worker before sending, or ask the owner; no approval grant changes this.",
                }),
            ))
        }
    }
}

/// Refused sends from a worker that is not active, by (origin, target,
/// pause time, text): when the first was refused and how often it came again.
/// `None` the first time (the caller refuses and records it), then
/// `Some((first_refused_at, repeats))`. In memory and bounded: a restart
/// forgets, and the next resend is refused once more, which is honest.
pub(super) fn refused_send_seen(origin: &str, target: &str, since: i64, text: &str, now: i64) -> Option<(i64, u64)> {
    use std::hash::{Hash, Hasher};
    const MAX: usize = 4096;
    // (origin, target, since, text hash) -> (first refused at, repeats)
    type Seen = std::collections::HashMap<(String, String, i64, u64), (i64, u64)>;
    static SEEN: std::sync::LazyLock<std::sync::Mutex<Seen>> =
        std::sync::LazyLock::new(Default::default);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.trim().hash(&mut h);
    let key = (origin.to_string(), target.to_string(), since, h.finish());
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(entry) = seen.get_mut(&key) {
        entry.1 += 1;
        return Some(*entry);
    }
    if seen.len() >= MAX {
        tracing::warn!(entries = seen.len(), measured = true, n_considered = seen.len(),
            verdict = "inactive_sender_refusals_forgotten", "the refused-send record is full; it starts over");
        seen.clear();
    }
    seen.insert(key, (now, 0));
    None
}

/// Refuse a delivery probe aimed at a real worker (F8(d), AMUX-5241). See
/// `send_probe` for the incident: a `[send-pipeline-test]` probe was typed into
/// the wingtip pane, a customer-facing lane, by an ad-hoc curl. Checked before
/// anything is reserved, queued or recorded, so a refused probe leaves no
/// trace in the lane beyond the event that says it was refused.
pub(crate) async fn probe_refusal(
    state: &AppState,
    name: &str,
    headers: &HeaderMap,
    text: &str,
) -> Option<Response> {
    let tag = super::super::send_probe::probe_tag(text)?;
    if !scoped_gate_on(name, super::super::send_probe::GATE_KEY) {
        return None;
    }
    let origin = hdr_worker(headers);
    let flag = scoped_setting_in(&home(), name, super::super::send_probe::TARGET_FLAG);
    if super::super::send_probe::is_probe_target(name, flag.as_deref()) {
        tracing::info!(origin = %origin, target = %name, tag, measured = true, n_considered = 1,
            verdict = "probe_allowed", "delivery probe addressed to a designated probe lane");
        return None;
    }
    let reason = format!(
        "send refused: '[{tag}]' is a delivery probe and '{name}' is a real worker. Probes go only to \
         lanes named {} or lanes that set {}=1.",
        super::super::send_probe::PROBE_PREFIXES.map(|p| format!("{p}*")).join(", "),
        super::super::send_probe::TARGET_FLAG,
    );
    tracing::warn!(origin = %origin, target = %name, tag, measured = true, n_considered = 1,
        verdict = "probe_refused", "{reason}");
    emit_event(
        state,
        name,
        "send.probe_refused",
        Some(json!({"origin": origin, "target": name, "tag": tag})),
        None,
        "probe-guard",
    )
    .await;
    Some(jresp(
        StatusCode::FORBIDDEN,
        json!({
            "ok": false, "error": reason, "blocked": "probe", "code": "probe_target_refused",
            "what_to_do": "Create or reuse a probe lane (e.g. probe-<purpose>) or set CC_PROBE_TARGET=1 on the lane that exists for testing, and send the probe there.",
        }),
    ))
}

/// Is `origin` the Chat tab of `target` (`<target>@chat`)?
pub(crate) fn chat_tab_of(origin: &str, target: &str) -> bool {
    super::super::chat_worker::companion_parent(origin) == Some(target)
}

/// A chat speaks for the owner, so its input reaches any worker the owner's
/// would, isolated ones included (owner, 2026-10-10: "chats should be able to
/// interact with a worker, write, read, interact etc even if its isolated").
/// A chat is a worker's Chat tab or a worker whose type is `chat`; both are
/// conversations only the owner starts. Widens AMUX-5350's own-tab exception,
/// which refused a chat's card note and a chat's send to any other worker.
pub(crate) fn chat_speaks_for_owner(origin: &str) -> bool {
    // Converse's sidecar is a sidecar: its worker's reach, not the owner's (2026-12-18).
    !origin.is_empty()
        && !origin.ends_with(super::super::chat_worker::CONVERSE_SUFFIX)
        && (is_chat_companion(origin)
            || crate::api::worker_exec::worker_type_of(origin).as_str() == "chat")
}

/// ADMIN GROUP (owner, 2026-10-17: "workers in the group called admin should
/// have the ability to do anything. meaning even if its isolated work with
/// other workers"; later the same day: "admin workers should be able to do
/// anything"). A member of `admin` (its `CC_TAGS`) acts with the owner's
/// reach: it messages any worker across groups and receive policies, sends to
/// isolated workers, its input is never treated as amux automation, and it
/// passes the owner-only gates through [`admin_origin`], which keeps its name
/// in the audit trail.
pub(crate) const ADMIN_GROUP: &str = "admin";

pub(crate) fn is_admin_worker(origin: &str) -> bool {
    !origin.is_empty() && lane_groups(origin).contains(ADMIN_GROUP)
}

/// The admin-group worker behind a request, if any. Every owner-only gate (group
/// membership, owner-only scope keys, vault secrets, grant decisions, standing
/// approvals, fleet-wide defaults) lets this caller through as the owner and
/// keeps its name for the audit trail (owner, 2026-10-17: "admin workers
/// should be able to do anything").
pub(crate) fn admin_origin(headers: &HeaderMap, gate: &str) -> Option<String> {
    let w = crate::api::groups::hdr_worker(headers);
    if !is_admin_worker(&w) { return None; }
    tracing::info!(origin = %w, gate, verdict = "admin_group_owner_gate", measured = true, n_considered = 1,
        "an admin-group worker passed an owner-only gate");
    Some(w)
}

/// Owner-equivalent worker input: a chat (see [`chat_speaks_for_owner`]) or an
/// admin-group worker. Every gate that exempts the owner's own send reads this.
/// How the send path treats a message from `origin` to `name`.
///
/// Owner input: a person (empty origin), a chat or an admin-group worker, and,
/// into an ISOLATED worker, a lane the owner paired with it in CC_PEERS on both
/// sides. The pairing is owner configuration, like admin membership.
/// 2026-10-20/21: mxp-gs12 and tailspin-parity name each other and both are
/// isolated; the group gate (`peer_input_refusal`) and the route's isolation
/// gate (`isolated_peer_refusal`) already let the pair through, but the send
/// was still classified as automation here and refused 403 at the layer that
/// types ("amux automation is not delivered into it"), so every message went
/// through the owner by hand. The sender stays stamped on the text.
pub(crate) fn send_origin_for(origin: &str, name: &str) -> SendOrigin {
    if let Some(p) = super::super::sidecars::parent(origin) {
        // To its own worker, Converse relays what the owner just said, and an isolated worker takes
        // only owner input. A named sidecar is otherwise automation, so it cannot answer a
        // permission dialog its worker is waiting on.
        let relays = origin.ends_with(super::super::chat_worker::CONVERSE_SUFFIX) || session_is_isolated(name);
        return if p != name { send_origin_for(&p, name) } else if relays { SendOrigin::Owner } else { SendOrigin::Automation };
    }
    if origin.is_empty() || speaks_for_owner(origin) {
        return SendOrigin::Owner;
    }
    if origin != name && session_is_isolated(name) && bilateral_peers(origin, name) {
        tracing::info!(origin, target = name, verdict = "isolated_send_from_bilateral_peer", measured = true,
            n_considered = 1, "an isolated worker took a send from a lane both name in CC_PEERS (owner-configured pairing)");
        return SendOrigin::Owner;
    }
    // Typed like a paired peer's message. send_post still refuses it while the
    // admin worker is on a permission dialog.
    if session_is_isolated(name) && answers_admin(origin, name) {
        tracing::info!(origin, target = name, verdict = "isolated_send_from_admin_reply", measured = true,
            n_considered = 1, "an isolated admin worker took an answer to a message it sent");
        return SendOrigin::Owner;
    }
    SendOrigin::Automation
}

pub(crate) fn speaks_for_owner(origin: &str) -> bool {
    if chat_speaks_for_owner(origin) { return true; }
    let admin = is_admin_worker(origin);
    // A roster asking who a worker may reach passes no gate; logging it wrote
    // 2,250 INFO lines per server start (Mac RCA 20261118-153034).
    if admin && !super::super::worker_messaging::quiet() {
        tracing::info!(origin, verdict = "admin_group_owner_reach", measured = true, n_considered = 1,
            "an admin-group worker passed an owner-only gate");
    }
    admin
}

pub(super) async fn isolated_peer_refusal(
    state: &AppState,
    name: &str,
    headers: &HeaderMap,
) -> Option<Response> {
    let origin = hdr_worker(headers);
    let origin = super::super::sidecars::parent(&origin).unwrap_or(origin);
    if super::super::org::local_member_actor(headers).is_some()
        || origin.is_empty()
        || origin == name
        || !session_is_isolated(name)
    {
        return None;
    }
    if is_admin_worker(&origin) {
        tracing::info!(origin = %origin, target = %name, measured = true, n_considered = 1,
            verdict = "isolated_send_from_admin", "an isolated worker took a send from an admin-group worker");
        return None;
    }
    if chat_speaks_for_owner(&origin) {
        let verdict = if chat_tab_of(&origin, name) { "isolated_send_from_own_chat_tab" } else { "isolated_send_from_chat" };
        tracing::info!(origin = %origin, target = %name, measured = true, n_considered = 1,
            verdict, "an isolated worker took a send from a chat (owner input)");
        return None;
    }
    if bilateral_peers(&origin, name) || answers_admin(&origin, name) {
        return None;
    }
    let reason = format!(
        "send refused: '{name}' is an isolated (raw-agent) worker; only its owner can send to it"
    );
    tracing::warn!(origin = %origin, target = %name, verdict = "isolated_target", "{reason}");
    emit_event(
        state,
        name,
        "send.isolated_refused",
        Some(json!({"origin": origin, "target": name})),
        None,
        "isolation",
    )
    .await;
    Some(jresp(
        StatusCode::FORBIDDEN,
        json!({
            "ok": false, "error": reason, "blocked": "isolated", "code": "isolated_target",
            // NAME EVERY TRUTHFUL PATH (gs12 review, finding 6). This text
            // said "only from the dashboard", so owner directives to mxp-gs12
            // were relayed as never-firing `0 0 1 1 *` schedules. The owner's
            // input also arrives through the worker's own Chat tab and through
            // any admin-group worker (`speaks_for_owner`).
            "what_to_do": format!(
                "An isolated worker takes input only from its owner: the dashboard, its own Chat tab \
                 ({name}@chat), or a worker in the `{ADMIN_GROUP}` group. To relay an owner directive, send it \
                 from one of those; a schedule is not a message channel. No approval can authorize peer delivery."
            ),
            "owner_paths": [format!("{name}@chat"), format!("group:{ADMIN_GROUP}"), "dashboard"],
        }),
    ))
}

/// Message IDs a send task in THIS process is still working on (AMUX-4594).
/// A reservation outside this set with no receipt belongs to no live send: a
/// handler dropped before AMUX-4589, or a process that has since restarted.
pub(super) fn send_in_flight() -> &'static std::sync::Mutex<std::collections::HashMap<(String, String), usize>>
{
    static IN_FLIGHT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(String, String), usize>>,
    > = std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

/// Holds a message ID in [`send_in_flight`] and removes it when dropped, which
/// includes a send task that panics.
pub(super) struct InFlightSend(pub(super) Option<(String, String)>);

impl InFlightSend {
    pub(super) fn enter(name: &str, msg_id: &str) -> Self {
        if msg_id.is_empty() {
            return Self(None);
        }
        let key = (name.to_string(), msg_id.to_string());
        if let Ok(mut set) = send_in_flight().lock() {
            *set.entry(key.clone()).or_default() += 1;
        }
        Self(Some(key))
    }
}

impl Drop for InFlightSend {
    fn drop(&mut self) {
        if let Some(key) = self.0.take() {
            if let Ok(mut set) = send_in_flight().lock() {
                if let Some(count) = set.get_mut(&key) {
                    *count -= 1;
                    if *count == 0 {
                        set.remove(&key);
                    }
                }
            }
        }
    }
}

/// A poisoned registry answers "in flight", so it can never release anything.
pub(super) fn send_is_in_flight(name: &str, msg_id: &str) -> bool {
    send_in_flight()
        .lock()
        .map(|set| set.contains_key(&(name.to_string(), msg_id.to_string())))
        .unwrap_or(true)
}
