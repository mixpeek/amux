use super::*;

/// The `Migrate` tables a plain `SET session=?1 WHERE session=?2` handles —
/// everything except the ones [`RENAME_MIGRATIONS`] already covers with custom
/// SQL (those filter on `deleted IS NULL` or touch a second column).
pub fn simple_rename_tables() -> Vec<&'static str> {
    SESSION_SCOPED_FIELDS
        .iter()
        .filter(|(field, d)| {
            matches!(d, RenameDisposition::Migrate)
                && !field.contains('.')
                && !RENAME_MIGRATIONS.iter().any(|(custom, _)| custom == field)
        })
        .map(|(t, _)| *t)
        .collect()
}

pub const RENAME_MIGRATIONS: [(&str, &str); 16] = [
    (
        "issues",
        "UPDATE issues SET session=?1 WHERE session=?2 AND deleted IS NULL",
    ),
    // BEYOND PYTHON, and the reason AMUX-3749 exists: the cascade
    // migrated a card's OWNER and left the two columns that address
    // OTHER lanes pointing at the dead name. `amux-rust` was renamed
    // to `amux` and cards still named `amux-rust` as reviewer, so
    // the reviewer nudge addressed a session that no longer existed
    // and the cards sat in `review` with nobody coming. Same column
    // family, same failure, so shepherd goes with it.
    (
        "issues.reviewer",
        "UPDATE issues SET reviewer=?1 WHERE reviewer=?2 AND deleted IS NULL",
    ),
    (
        "issues.shepherd",
        "UPDATE issues SET shepherd=?1 WHERE shepherd=?2 AND deleted IS NULL",
    ),
    (
        "issues.requested_by",
        "UPDATE issues SET requested_by=?1 WHERE requested_by=?2 AND deleted IS NULL",
    ),
    (
        "issues.callback_session",
        "UPDATE issues SET callback_session=?1 WHERE callback_session=?2 AND deleted IS NULL",
    ),
    (
        "issues.lease_owner",
        "UPDATE issues SET lease_owner=?1 WHERE lease_owner=?2 AND deleted IS NULL",
    ),
    (
        "schedules",
        "UPDATE schedules SET session=?1 WHERE session=?2",
    ),
    (
        "session_gates",
        "UPDATE session_gates SET session=?1 WHERE session=?2",
    ),
    (
        "saved_messages",
        "UPDATE saved_messages SET session=?1 WHERE session=?2",
    ),
    (
        "board_overlap_coordination.owner_session",
        "UPDATE board_overlap_coordination SET owner_session=?1 WHERE owner_session=?2",
    ),
    (
        "board_overlap_callbacks.target_session",
        "UPDATE board_overlap_callbacks SET target_session=?1 WHERE target_session=?2",
    ),
    // A chat bridge link to a worker's thread (`w:<worker>`), in `conv` or
    // its /link default `default_conv`: chat routing, so it follows the name.
    // Not in SESSION_SCOPED_FIELDS, which lists columns holding a bare name.
    (
        "bridge_links.conv",
        "UPDATE bridge_links
            SET conv = CASE WHEN conv = 'w:' || ?2 THEN 'w:' || ?1 ELSE conv END,
                default_conv = CASE WHEN default_conv = 'w:' || ?2 THEN 'w:' || ?1 ELSE default_conv END
          WHERE conv = 'w:' || ?2 OR default_conv = 'w:' || ?2",
    ),
    // Live authority and routing held by a worker NAME in columns that are
    // not called `session`, so SESSION_SCOPED_FIELDS cannot see them
    // (2026-12-10, owner: "make sure renaming a worker degrades nothing").
    // A standing approval scoped `worker:<old>` stops answering the renamed
    // worker's asks.
    (
        "standing_approvals.scope",
        "UPDATE standing_approvals SET scope = 'worker:' || ?1 WHERE scope = 'worker:' || ?2",
    ),
    // A signal subscription filtered to, or delivering to, the old name
    // fires for nobody.
    (
        "signal_subscriptions.session_filter",
        "UPDATE signal_subscriptions SET session_filter = ?1 WHERE session_filter = ?2",
    ),
    (
        "signal_subscriptions.action_target",
        "UPDATE signal_subscriptions SET action_target = ?1 WHERE action_target = ?2",
    ),
    // An UNDECIDED approval card answers its requester; a decided one is a
    // record and keeps the name it was filed under.
    (
        "_amux_approval_cards.requester",
        "UPDATE _amux_approval_cards SET requester = ?1 WHERE requester = ?2 AND decided_at IS NULL",
    ),
];

/// Does this name resolve to a REGISTERED worker?
///
/// `reviewer` and `shepherd` are free-text columns — nothing validates them at
/// write time — so a typo, a human's name, or a lane that has since been
/// renamed all park a card on somebody no nudge can reach. This is the one
/// predicate for "can amux address this name", so the board and the session
/// verbs cannot disagree about it.
/// Why `owner` cannot use `reviewer` for peer review, or `None` if it can.
///
/// ONE PREDICATE FOR TWO QUESTIONS THAT WERE ANSWERED SEPARATELY (AMUX-3771).
/// The board asked only "is this a registered worker" before routing a review
/// nudge. Messaging asks a second question — `cross_group_send_ok` — and only
/// the send API ever asked it, so the board could hand a lane a reviewer it was
/// not allowed to talk to.
///
/// The result was a system inconsistent in the direction that surprises: review
/// crossed groups silently, conversation about it was refused. A card then sits
/// in `review`, which reads healthy, while the two parties cannot correspond.
///
/// The escapes are the ones that already exist and are already documented in
/// the refusal text: `CC_RECEIVE_ANY=1` on the reviewer if it is a fleet-wide
/// routing target (which is exactly what a designated cross-lane reviewer IS),
/// or `CC_SEND_ALLOW` on the owner. Refusing here does not decide which; it
/// forces the decision to be written down somewhere instead of emerging from a
/// worker description nothing enforces.
pub fn reviewer_unreachable_reason(owner: &str, reviewer: &str) -> Option<String> {
    if !session_is_registered(reviewer) {
        return Some(format!(
            "`{reviewer}` is not a registered worker — reassign to a lane, or move the card to \
             needsyou if a human owes the review"
        ));
    }
    // A paused or archived reviewer is named as such, not given the cross-group
    // advice below: no CC_RECEIVE_ANY makes an inactive lane a peer (AMUX-4566).
    if let Some(why) = lifecycle_interaction_refusal(
        owner,
        lane_lifecycle(owner),
        reviewer,
        lane_lifecycle(reviewer),
    ) {
        return Some(why);
    }
    // The SAME rule worker-to-worker messaging uses, so a reviewer you cannot
    // message can never become a reviewer you are waiting on.
    cross_group_send_ok(owner, reviewer).err().map(|why| {
        format!(
            "{owner} cannot reach it for the conversation the review requires. {why} \
             A designated cross-lane reviewer should carry CC_RECEIVE_ANY=1."
        )
    })
}

pub fn session_is_registered(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && valid_session_name(n) && env_path(n).exists()
}

/// The degraded predicate, in ONE place. The hourly watch and the debug view
/// both call it, so a view cannot disagree with the mechanism it describes —
/// the drift ethos rule 1 names, which has cost this repo five separate
/// over/under-filtered views.
pub fn is_degraded(generations: u32) -> bool {
    generations >= GENERATIONS_WARN_AT
}

/// Every registered lane and how many compaction generations deep it is.
///
/// ONE enumeration, shared by the debug view and the hourly watch, so the two
/// cannot disagree about which lanes count — a view that re-derives the
/// mechanism's predicate drifts the moment either changes (ethos rule 1).
pub(crate) fn generation_census() -> Vec<(String, Option<u32>)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(sessions_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("env") {
                continue;
            }
            if let Some(lane) = p.file_stem().and_then(|s| s.to_str()) {
                let g = conversation_generations(lane);
                out.push((lane.to_string(), g));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// `GET /api/debug/context-health` — how degraded each lane's conversation is.
///
/// This endpoint IS the fix for AMUX-3742 as much as the recycle verb is. The
/// report was "amux claude performs worse than raw claude, same model, same
/// prompt", and nothing in amux could express the difference, so it stayed a
/// feeling for months while the answer was sitting in every transcript. Model
/// and effort were the same on both sides; compaction generations were not.
pub async fn debug_context_health() -> Response {
    let mut running: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(o) = tmux(&["list-sessions", "-F", "#{session_name}"]).await {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            if let Some(n) = line.trim().strip_prefix("amux-") {
                running.insert(n.to_string());
            }
        }
    }
    let mut lanes: Vec<Value> = Vec::new();
    let (mut measured, mut unmeasurable, mut over) = (0u32, 0u32, 0u32);
    for (lane, gens) in generation_census() {
        let mb = transcript_path_for(&lane)
            .and_then(|t| std::fs::metadata(t).ok())
            .map(|m| m.len() / (1024 * 1024));
        match gens {
            Some(g) => {
                measured += 1;
                if is_degraded(g) {
                    over += 1;
                }
            }
            None => unmeasurable += 1,
        }
        let scan = compact_scan_of(&lane);
        let lane_meta = load_meta(&lane);
        lanes.push(json!({
            "session": lane,
            "generations": gens,
            // NOT inferable from `generations: null` alone — a lane that
            // has never compacted and one nobody could measure must not
            // read the same (ethos rule 4).
            "measured": gens.is_some(),
            "why_unmeasured": gens.is_none().then(|| {
                if meta_str(&load_meta(&lane), "cc_conversation_id").is_empty() {
                    "no conversation id yet (never started, or recycled and not restarted)"
                } else {
                    "conversation id recorded but its transcript is missing"
                }
            }),
            "running": running.contains(&lane),
            "transcript_mb": mb,
            // gs12 review finding 12: the context size the last two
            // compactions fired at. A drop past 30% is a smaller window.
            "compact_pre_tokens_prev": scan.and_then(|s| s.pre_tokens_prev),
            "compact_pre_tokens_last": scan.and_then(|s| s.pre_tokens_last),
            "compact_window_shrank": scan.map(|s| compact_window_shrank(&s)),
            "launch_model": meta_str(&lane_meta, "launch_model"),
            "launch_compact_window": lane_meta.get("launch_compact_window").cloned(),
        }));
    }
    lanes.sort_by_key(|l| {
        std::cmp::Reverse(l.get("generations").and_then(Value::as_u64).unwrap_or(0))
    });
    let n_lanes = lanes.len();
    j200(crate::api::measured::measured(
        json!({
        "note": "compaction generations per lane: how many times this conversation has been \
                 summarized away. A raw `claude` in a terminal sits at 0; an amux lane resumes \
                 forever, so it answers from a summary of a summary. Measured 2026-08-26 across \
                 every transcript active since 08-05: amux median 8 / max 215, raw median 0 / \
                 max 32 — same models, same effort, same first-turn token baseline.",
        "sessions": lanes.len(),
        // RENAMED for AF-320. This was `measured`, an integer, on the one
        // endpoint that already had the right instinct — and the contract needs
        // `measured` to be the boolean "did this probe run". Two meanings on one
        // key is worse than either, so the count takes the specific name.
        "lanes_measured": measured,
        "unmeasurable": unmeasurable,
        "over_warn_threshold": over,
        "warn_at": GENERATIONS_WARN_AT,
        "remedy": "amux fresh <session> — keeps the worker (env, cards, memory, groups) and \
                   starts its conversation over. Never automatic: the conversation is the lane's \
                   accumulated work, so discarding it is the owner's call (ethos rule 8).",
        "lanes": lanes,
        }),
        n_lanes,
    ))
}

/// The display name a transcript CURRENTLY carries — the last `customTitle` /
/// `sessionName` record in the file, not the first (AMUX-2612).
///
/// A Claude transcript is append-only and `--name` writes a NEW record rather
/// than rewriting line 0, so the first line holds the name the conversation
/// was BORN with for the life of the file. Reading it was a silent staleness
/// bug with no expiry: session `amux` was renamed from `amux-rust` and its
/// transcript's line 0 still says 'amux-rust' 20,748 lines later. Anything
/// resolving a session by title therefore matched the dead name and could
/// never match the live one — and, worse, made the `--name` re-pin on the
/// resume path invisible, so fixing only the writer half would have looked
/// like it did nothing.
///
/// Bounded on purpose: the tail read is capped, and the first line is the
/// fallback when the cap contains no name record (a short or long-silent
/// transcript), so this is never more expensive than the scan it replaces by
/// more than one tail read.
/// The title of a transcript, remembered until the file changes (AF-1146). A
/// lane with no recorded conversation matches its name against every transcript
/// in its project, and each read parses a 256 KB tail, so the fleet build spent
/// 405 of 829 samples here on files that had not moved.
pub(super) fn transcript_display_name(jf: &Path) -> Option<String> {
    type Names = std::collections::HashMap<PathBuf, (u64, std::time::SystemTime, Option<String>)>;
    const MAX_REMEMBERED: usize = 20_000;
    static NAMES: std::sync::OnceLock<std::sync::Mutex<Names>> = std::sync::OnceLock::new();
    let names = NAMES.get_or_init(Default::default);
    let meta = std::fs::metadata(jf).ok()?;
    let (len, mtime) = (meta.len(), meta.modified().ok()?);
    if let Ok(names) = names.lock() {
        if let Some((l, m, name)) = names.get(jf) {
            if *l == len && *m == mtime {
                return name.clone();
            }
        }
    }
    let name = read_transcript_display_name(jf);
    if let Ok(mut names) = names.lock() {
        if names.len() >= MAX_REMEMBERED {
            names.clear();
        }
        names.insert(jf.to_path_buf(), (len, mtime, name.clone()));
    }
    name
}

pub(super) fn read_transcript_display_name(jf: &Path) -> Option<String> {
    const NAME_TAIL_BYTES: u64 = 256 * 1024;
    let pick = |rec: &Value| -> Option<String> {
        for k in ["customTitle", "sessionName"] {
            if let Some(s) = rec.get(k).and_then(Value::as_str) {
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
        None
    };
    // Latest wins: iterate the tail forward and keep the last hit.
    let mut latest = None;
    for rec in iter_jsonl_tail(jf, NAME_TAIL_BYTES) {
        if let Some(n) = pick(&rec) {
            latest = Some(n);
        }
    }
    if latest.is_some() {
        return latest;
    }
    use std::io::BufRead;
    let f = std::fs::File::open(jf).ok()?;
    let mut first = String::new();
    std::io::BufReader::new(f).read_line(&mut first).ok()?;
    pick(&serde_json::from_str::<Value>(&first).ok()?)
}

/// conv-id (transcript file stem) -> owning lane, from every session meta's
/// `cc_conversation_id` claim. TTL-cached: it reads ~113 small meta files and
/// its consumers run per fleet pass.
///
/// This is the CLAIM side of conversation ownership — a decision amux
/// recorded — as opposed to the transcript's own title records, which are
/// labels that go stale across a rename (session `amux` still titled
/// 'amux-rust' 20k lines later). AMUX-2612 established the precedence for
/// `session_jsonl_path`; `conversation_owner` below applies the same order to
/// every other reader so there is one answer to "whose conversation is this",
/// not four.
pub(crate) fn conversation_claims() -> std::collections::BTreeMap<String, String> {
    use std::sync::{Mutex, OnceLock};
    // Keyed on the sessions dir and META_GEN as well as age: the bleed guard
    // in session_jsonl_path reads it once per lookup, and a claim saved a
    // moment ago must already exclude that conversation there.
    type Cache = (f64, PathBuf, u64, std::collections::BTreeMap<String, String>);
    static C: OnceLock<Mutex<Cache>> = OnceLock::new();
    let now = now_f64();
    let dir = sessions_dir();
    let generation = META_GEN.load(std::sync::atomic::Ordering::Relaxed);
    let cache = C.get_or_init(|| Mutex::new((0.0, PathBuf::new(), 0, std::collections::BTreeMap::new())));
    if let Ok(g) = cache.lock() {
        if now - g.0 < 30.0 && g.1 == dir && g.2 == generation && !g.3.is_empty() {
            return g.3.clone();
        }
    }
    let mut map = std::collections::BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("env") {
                continue;
            }
            let Some(lane) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // Claude conversation claims cannot identify a different provider's run.
            if provider_of(&parse_env(lane)) != "claude" {
                continue;
            }
            let cid = meta_str(&load_meta(lane), "cc_conversation_id");
            if !cid.is_empty() {
                map.insert(cid, lane.to_string());
            }
        }
    }
    if let Ok(mut g) = cache.lock() {
        *g = (now, dir, generation, map.clone());
    }
    map
}

/// The owning lane of a conversation transcript: the meta CLAIM first, the
/// transcript's LAST title record second, "" for an ad-hoc conversation amux
/// does not own.
///
/// Every reader of "which lane does this transcript belong to" goes through
/// here. Before this there were four spellings and three of them read the
/// FIRST line — reintroducing the staleness AMUX-2612 fixed, which is how the
/// `amux` lane's subagents, tokens and model were all being attributed to
/// `amux-rust`, its pre-rename name (owner, 2026-08-11: "ensure they're
/// always in sync").
pub(crate) fn conversation_owner(
    conv: &Path,
    claims: &std::collections::BTreeMap<String, String>,
) -> String {
    if let Some(stem) = conv.file_stem().and_then(|s| s.to_str()) {
        if let Some(lane) = claims.get(stem) {
            return lane.clone();
        }
    }
    transcript_display_name(conv).unwrap_or_default()
}

/// Model + total context tokens read straight out of a lane's own transcript.
///
/// WHY THE SERVER DOES THIS ITSELF (2026-08-11, AMUX-2829/AMUX-2676): the
/// reporting hook DOES extract both, correctly — verified end to end, an 86-byte
/// rich body with model and tokens. It reaches nobody. Every real lane posts a
/// 37/39/41-byte `{state, source}` body, which is the byte-exact shape of the
/// PREDECESSOR script, because CLAUDE CODE LOADS HOOK CONFIG AT SESSION START
/// and all ~47 lanes were started before settings.json was repointed. Measured
/// over 292 report POSTs: 0 rich bodies from a real session, 3 from my own
/// synthetic tests. Editing files on disk cannot fix that — the command string
/// is already baked into each running process.
///
/// So the evidence has to come from somewhere a running lane cannot withhold.
/// The transcript is the harness's own structured record, the server can already
/// resolve it per session, and reading it is not the terminal-scraping D1 warns
/// about: no rendered UI, no regex over a pane, just the JSONL the harness
/// writes. A REPORT still wins when one carries these fields — this only fills
/// the gap, so the D1 direction (the model reporting its own state) is intact
/// and this quietly stops being load-bearing as lanes restart.
///
/// Tail-bounded and TTL-cached: /api/sessions is polled hard and there are ~47
/// lanes, so an uncached full read would be a file scan per lane per poll.
pub(super) type TranscriptEvidenceCache =
    std::collections::HashMap<String, (f64, Option<String>, Option<u64>)>;

pub(super) fn transcript_evidence_cache() -> &'static std::sync::Mutex<TranscriptEvidenceCache> {
    static EV: std::sync::OnceLock<std::sync::Mutex<TranscriptEvidenceCache>> =
        std::sync::OnceLock::new();
    EV.get_or_init(Default::default)
}

pub(super) fn transcript_evidence_ttl() -> f64 {
    crate::environment::process("AMUX_TRANSCRIPT_EVIDENCE_TTL_S")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(15.0)
}

pub(super) fn prune_transcript_evidence(cache: &mut TranscriptEvidenceCache, now: f64, ttl: f64) -> usize {
    let before = cache.len();
    cache.retain(|_, (at, _, _)| now - *at <= ttl.max(300.0));
    let removed = before - cache.len();
    if removed > 0 {
        cache.shrink_to_fit();
    }
    removed
}

/// Also called by hourly maintenance, so inactive/deleted lanes do not need
/// another request to release their cached values and map allocation.
pub(crate) fn sweep_transcript_evidence() -> usize {
    transcript_evidence_cache()
        .lock()
        .map(|mut cache| {
            let removed =
                prune_transcript_evidence(&mut cache, now_f64(), transcript_evidence_ttl());
            if removed > 0 {
                tracing::info!(
                    removed,
                    remaining = cache.len(),
                    "transcript evidence cache expired"
                );
            }
            removed
        })
        .unwrap_or(0)
}

/// One WARN per non-claude session per PROCESS, so a residual foreign pointer
/// announces itself without a per-poll log flood. The builder restarts this
/// binary on every commit, so the set clears and the condition re-announces
/// rather than being reported once in the life of the box.
pub(super) fn foreign_transcript_seen() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// The signal the two-fixes rule owes the AMUX-4788 gate.
///
/// Same shape as the `--model`-in-CC_FLAGS WARN in the ollama launch arm: it
/// fires when amux is COMPENSATING for a mis-wire, so the condition is findable
/// by a `/api/logs` sweep instead of waiting for someone to read a meta file. It
/// only fires when a claude transcript really does resolve for this worker; a
/// non-claude lane that was never claude is silent, which is what makes a line
/// here mean something.
pub(super) fn warn_foreign_transcript_once(name: &str, provider: &str) {
    let Ok(mut seen) = foreign_transcript_seen().lock() else {
        return;
    };
    let first = seen.insert(name.to_string());
    // Released before the path lookup below, which touches the filesystem.
    drop(seen);
    if !first {
        return;
    }
    if let Some(p) = session_jsonl_path(name) {
        tracing::warn!(
            session = %name,
            provider = %provider,
            launch_binary = %launch_base_binary(provider),
            transcript = %p.display(),
            "non-claude worker still resolves to a Claude Code transcript; its model and token counts are not this worker's and are being refused (AMUX-4788)"
        );
    }
}

/// The model of the newest Codex turn in a rollout file: the last `turn_context` names it.
/// Reads the tail only, like the Claude reader below.
pub(crate) fn codex_rollout_last_model(path: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    const TAIL: u64 = 512_000;
    if len > TAIL {
        f.seek(std::io::SeekFrom::Start(len - TAIL)).ok()?;
    }
    let mut buf = String::new();
    f.read_to_string(&mut buf).ok()?;
    buf.lines().rev().find_map(|line| {
        let v: Value = serde_json::from_str(line).ok()?;
        if v["type"] != "turn_context" {
            return None;
        }
        v.pointer("/payload/model").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty()).map(str::to_string)
    })
}

/// workspace-write turns network off unless `sandbox_workspace_write.network_access` is set,
/// and with `-a never` the worker cannot ask for it. So a default Codex worker could not
/// `git clone`, fetch or install a package ("Could not resolve host: github.com", amux Cloud
/// e2e C6-4, 2026-10-18). The sandbox still confines writes to the workspace. A flag that
/// already names network_access wins.
pub(super) fn codex_allow_sandbox_network(opts: &mut String) {
    if opts.contains("workspace-write") && !opts.contains("network_access") {
        *opts += " -c sandbox_workspace_write.network_access=true";
    }
}

/// The amux Craft tools for a Codex worker, as one `-c` override.
///
/// Codex reads its own config and never `~/.amux/mcp.json`, so Claude workers
/// had Craft and Codex workers did not (owner, 2026-12-19: every worker uses
/// Craft, "it can choose whatever amux craft tools it wants"). Only `craft` is
/// passed: the registry's other servers carry sign-ins, which do not belong in
/// a command line. Codex gives a tool server almost no environment, so the
/// variables the proxy reads (its name, its folders) are forwarded by name.
/// Its calls are pre-approved, for this server only: workers launch with
/// `-a never`, where Codex refuses any tool call that would ask (measured
/// 2026-12-19, "requires approval, but approval policy is never"). The proxy
/// confines each app to the worker's folder and the folders the owner set.
/// Empty when the owner removed Craft from the registry or CC_MCP is off.
pub(super) fn codex_craft_opt(registry: &str, cc_mcp: &str) -> String {
    if matches!(cc_mcp.trim().to_lowercase().as_str(), "off" | "none" | "0") {
        return String::new();
    }
    let Ok(reg) = serde_json::from_str::<Value>(registry) else {
        tracing::warn!(verdict = "codex_craft_registry_unreadable", measured = false,
            "~/.amux/mcp.json is not JSON, so a Codex worker starts without the Craft tools");
        return String::new();
    };
    let Some(craft) = reg.pointer("/mcpServers/craft") else { return String::new() };
    let Some(command) = craft["command"].as_str() else { return String::new() };
    let args: Vec<&str> = craft["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    // A JSON string is a valid TOML basic string.
    let cfg = format!(
        "mcp_servers.craft={{command={},args={},env_vars={},tool_timeout_sec=600,default_tools_approval_mode=\"approve\"}}",
        json!(command), json!(args),
        json!(["AMUX_SESSION", "AMUX_HOME", "AMUX_CRAFT_DIR", "AMUX_CRAFT_ROOTS", "AMUX_TOOLS_ROOT",
               "AMUX_TOOLS_IDLE_S", "AMUX_TOOLS_CALL_TIMEOUT_S", "TMPDIR"]),
    );
    format!(" -c {}", sh_quote(&cfg))
}

pub(crate) fn transcript_evidence(name: &str) -> (Option<String>, Option<u64>) {
    // BEFORE the cache and before any IO, because this function parses one
    // vendor's file format and a worker that does not write it has no evidence
    // here to read (AMUX-4788, `writes_claude_transcript`). The honest empty is
    // the answer; the previous answer was another provider's model.
    //
    // Returning early also skips `session_jsonl_path`, whose last resort scans
    // the project dir AND every sibling's meta — real work, done per poll, to
    // produce a value that could only ever be wrong for these providers.
    let provider = provider_of(&parse_env(name));
    // Codex names its model in its own rollout file. Without this a Codex worker with no explicit
    // --model showed the dashboard's guessed default (gpt-6-luna) while Codex ran GPT-5.5
    // (amux Cloud e2e, 2026-10-18).
    let codex = launch_base_binary(&provider) == "codex";
    if !codex && !writes_claude_transcript(&provider) {
        warn_foreign_transcript_once(name, &provider);
        return (None, None);
    }
    let ttl = transcript_evidence_ttl();
    let now = now_f64();
    let cache = transcript_evidence_cache();
    if let Ok(g) = cache.lock() {
        if let Some((at, m, t)) = g.get(name) {
            if now - at < ttl {
                return (m.clone(), *t);
            }
        }
    }
    let (mut model, mut tokens) = (None, None);
    if codex {
        model = codex_rollout_path(name).and_then(|p| codex_rollout_last_model(&p));
    } else if let Some(path) = session_jsonl_path(name) {
        if let Ok(f) = std::fs::File::open(&path) {
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            // Tail only. A long-running lane's transcript reaches hundreds of
            // MB; the last records are the only ones that describe NOW.
            const TAIL: u64 = 512_000;
            let mut buf = String::new();
            let mut rdr = std::io::BufReader::new(f);
            if len > TAIL {
                use std::io::Seek;
                let _ = rdr.seek(std::io::SeekFrom::Start(len - TAIL));
            }
            use std::io::Read;
            let _ = rdr.read_to_string(&mut buf);
            // Backwards: the LAST record that carries each field wins, and
            // stopping early avoids parsing the whole tail once both are found.
            for line in buf.lines().rev() {
                if model.is_some() && tokens.is_some() {
                    break;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let msg = &v["message"];
                if model.is_none() {
                    if let Some(m) = msg["model"].as_str().filter(|m| !m.is_empty()) {
                        model = Some(m.to_string());
                    }
                }
                if tokens.is_none() {
                    let u = if msg["usage"].is_object() {
                        &msg["usage"]
                    } else {
                        &v["usage"]
                    };
                    if u.is_object() {
                        let g = |k: &str| u[k].as_u64().unwrap_or(0);
                        let t = g("input_tokens")
                            + g("cache_read_input_tokens")
                            + g("cache_creation_input_tokens")
                            + g("output_tokens");
                        if t > 0 {
                            tokens = Some(t);
                        }
                    }
                }
            }
        }
    }
    if let Ok(mut g) = cache.lock() {
        prune_transcript_evidence(&mut g, now, ttl);
        g.insert(name.to_string(), (now, model.clone(), tokens));
    }
    (model, tokens)
}

/// Newest JSONL for a session (py:5590 _session_jsonl_path_uncached): meta
/// conv-id first, then title match, then the single unclaimed candidate.
/// `<projects>/<any project>/<conv_id>.jsonl`, if one exists.
///
/// A find is remembered and re-checked with one stat. Uncached, every
/// sessions-list build re-walked every project dir for each lane found this
/// way: 8,262 dirs on 2026-10-31, and the walk's stats were a fifth of the
/// server's CPU while the Mac sat at load 29 on 28 cores (RCA
/// 20261031-164721).
///
/// ONE WALK ANSWERS EVERYBODY (2026-12-24). A deploy empties the memory, and
/// then each conversation had a walk of its own, up to 16 at once for the same
/// one: 520 walks of 13,000 dirs in 52 min, 66 min of thread time. Listing the
/// dirs costs what looking for one name in each does, so a walk now remembers
/// every conversation it passes; one runs at a time, and whoever waited for it
/// takes its answer. A walk slower than 250 ms logs
/// `transcript_conversation_scan_slow`.
pub(crate) fn find_conversation_jsonl(projects: &Path, conv_id: &str) -> Option<PathBuf> {
    static HITS: std::sync::OnceLock<ConversationHits> = std::sync::OnceLock::new();
    find_conversation_jsonl_in(projects, conv_id, HITS.get_or_init(Default::default)).0
}

/// What the last walk of each projects dir saw.
#[derive(Default)]
pub(super) struct ConversationHits {
    pub(super) seen: std::sync::Mutex<std::collections::HashMap<PathBuf, ConversationWalk>>,
    /// Held for the length of a walk, never while only reading `seen`.
    pub(super) walking: std::sync::Mutex<()>,
}

pub(super) struct ConversationWalk {
    pub(super) started: std::time::Instant,
    /// conversation id -> its project dir, which its neighbours share.
    pub(super) dirs: std::collections::HashMap<String, std::sync::Arc<Path>>,
}

impl ConversationHits {
    /// The remembered path, if its file is still there.
    pub(super) fn get(&self, projects: &Path, conv_id: &str) -> Option<PathBuf> {
        let dir = self.seen.lock().ok()?.get(projects)?.dirs.get(conv_id)?.clone();
        Some(dir.join(format!("{conv_id}.jsonl"))).filter(|p| p.is_file())
    }
}

/// The path, and whether finding it walked the project dirs.
pub(super) fn find_conversation_jsonl_in(projects: &Path, conv_id: &str, hits: &ConversationHits) -> (Option<PathBuf>, bool) {
    if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains("..") {
        return (None, false);
    }
    if let Some(p) = hits.get(projects, conv_id) {
        return (Some(p), false);
    }
    let asked = std::time::Instant::now();
    let _walking = hits.walking.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // A walk that began after this was asked saw all there was to see.
    let answered = hits.seen.lock().is_ok_and(|s| s.get(projects).is_some_and(|w| w.started >= asked));
    if let Some(p) = hits.get(projects, conv_id) {
        return (Some(p), false);
    }
    if answered {
        return (None, false);
    }
    let started = std::time::Instant::now();
    let Ok(rd) = std::fs::read_dir(projects) else {
        return (None, true);
    };
    let (mut n, mut dirs) = (0usize, std::collections::HashMap::new());
    for project in rd.flatten() {
        n += 1;
        let project: std::sync::Arc<Path> = project.path().into();
        for f in std::fs::read_dir(&project).into_iter().flatten().flatten() {
            let name = f.file_name();
            let Some(id) = name.to_str().and_then(|f| f.strip_suffix(".jsonl")) else { continue };
            if !f.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.entry(id.to_string()).or_insert_with(|| project.clone());
            }
        }
    }
    let conversations = dirs.len();
    if let Ok(mut s) = hits.seen.lock() {
        s.insert(projects.to_path_buf(), ConversationWalk { started, dirs });
    }
    let found = hits.get(projects, conv_id);
    let ms = started.elapsed().as_millis() as u64;
    if ms > 250 {
        tracing::warn!(conv_id = %conv_id, ms, dirs = n, conversations, found = found.is_some(), measured = true,
            n_considered = n, verdict = "transcript_conversation_scan_slow",
            "finding a conversation's transcript walked every project dir slowly");
    }
    (found, true)
}

/// How long a conversation with no transcript waits before the next walk.
pub(super) fn next_miss_wait(previous: Option<std::time::Duration>) -> std::time::Duration {
    const FIRST: std::time::Duration = std::time::Duration::from_secs(600);
    const MOST: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
    previous.map_or(FIRST, |wait| (wait * 2).min(MOST))
}

/// conv id -> (epoch seconds of the last walk, seconds to wait). On disk because
/// the server restarts on every deploy, 58 times on 2026-11-01, and each restart
/// otherwise walks once more for every dead conversation (AF-1146).
pub(super) type ConversationMisses = std::collections::HashMap<String, (i64, u64)>;

pub(super) fn conversation_misses() -> &'static std::sync::Mutex<ConversationMisses> {
    static MISSES: std::sync::OnceLock<std::sync::Mutex<ConversationMisses>> =
        std::sync::OnceLock::new();
    MISSES.get_or_init(|| {
        let path = crate::api::settings::amux_home().join("transcript-misses.json");
        let saved = std::fs::read(path).ok();
        std::sync::Mutex::new(
            saved
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default(),
        )
    })
}

pub(super) fn conversation_miss_is_cached(conv_id: &str) -> bool {
    conversation_misses().lock().is_ok_and(|misses| {
        misses
            .get(conv_id)
            .is_some_and(|(at, wait)| now_i64().saturating_sub(*at) < *wait as i64)
    })
}

/// Records a miss and saves the map. True the first time this id is missed.
pub(super) fn remember_conversation_miss(conv_id: &str) -> bool {
    let Ok(mut misses) = conversation_misses().lock() else {
        return false;
    };
    let previous = misses
        .get(conv_id)
        .map(|(_, wait)| std::time::Duration::from_secs(*wait));
    let wait = next_miss_wait(previous).as_secs();
    let first = misses
        .insert(conv_id.to_string(), (now_i64(), wait))
        .is_none();
    let (path, tmp) = (
        crate::api::settings::amux_home().join("transcript-misses.json"),
        crate::api::settings::amux_home().join("transcript-misses.json.tmp"),
    );
    let saved = serde_json::to_vec(&*misses)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&tmp, bytes))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(error) = saved {
        tracing::warn!(%error, measured = true, n_considered = 1,
            verdict = "transcript_misses_not_saved",
            "the conversation miss map could not be saved; the next restart walks again");
    }
    first
}

pub(crate) fn session_jsonl_path(name: &str) -> Option<PathBuf> {
    let cfg = parse_env(name);
    let mut wd = cfg.get_or("CC_DIR", "").trim().to_string();
    // A chat worker with no configured dir runs its turns in a private
    // scratch dir (chat_worker::chat_work_dir), and its provider writes the
    // transcript under THAT cwd. Without this, every transcript reader
    // (rate-limit sweep, transcript history, owner-ask fallback) saw no
    // transcript for a default chat worker (AMUX-5263 parity audit).
    if wd.is_empty()
        && super::super::worker_exec::worker_type_of_env(cfg.get("CC_WORKER_TYPE")).as_str()
            == amux_core::worker_type::WorkerTypeId::CHAT
    {
        wd = super::super::chat_worker::default_chat_dir(name);
    }
    if wd.is_empty() {
        return None;
    }
    let meta = load_meta(name);
    let conv_id = meta_str(&meta, "cc_conversation_id");
    let cc_cwd = meta_str(&meta, "cc_cwd");
    // The worker's own Claude config folder (CLAUDE_CONFIG_DIR on its live
    // process), not always ~/.claude: see claude_config.
    let chome = super::super::claude_config::for_session(name);
    if !conv_id.is_empty() {
        for base in [cc_cwd.trim(), wd.as_str()] {
            if base.is_empty() {
                continue;
            }
            let cand = chome
                .join("projects")
                .join(project_name(base))
                .join(format!("{conv_id}.jsonl"));
            if cand.is_file() {
                return Some(cand);
            }
        }
        // A lane that changed directory records cc_cwd as the SUBdirectory,
        // while its transcript lives under the project it started in.
        // Measured 2026-10-01: gs12-restore's cc_cwd was
        // .../.worktrees/gs12-restore/server and its transcript sat under
        // -...-worktrees-gs12-restore, so no reader found it, and a restart
        // mid-delivery could not tell whether a signal wake had landed: it was
        // filed "interrupted" and never shown. The id is a UUID, so any
        // project holding <id>.jsonl is this conversation.
        // A miss is remembered, and logged once per conversation. Uncached,
        // every status sweep re-scanned every project dir for each stopped lane
        // whose transcript is gone and logged it: 4,061 WARN lines in 45 minutes
        // from 26 lanes (2026-10-01). The wait doubles per miss: at a flat 10
        // minutes, dead conversations came due together and cost 463 scans and
        // 1,431 s in 10 hours, up to 29 in a minute, inside the fleet build
        // whose overrun answers /api/sessions with 503 (AF-1146).
        let projects_dir = chome.join("projects");
        if !conversation_miss_is_cached(&conv_id) {
            if let Some(p) = find_conversation_jsonl(&projects_dir, &conv_id) {
                return Some(p);
            }
            let first = remember_conversation_miss(&conv_id);
            if first {
                tracing::warn!(session = %name, conv_id = %conv_id, measured = true, n_considered = 1,
                    verdict = "transcript_conversation_not_found",
                    "the lane's recorded conversation id has no transcript in any project; falling back to the project-dir guess");
            }
        }
    }
    // A Work terminal's folder can be shared, and it is never guessed for: its
    // own conversation by name, or none.
    if env_flag_on(cfg.get("CC_WORK")) {
        return own_conversation(name).and_then(|id| find_conversation_jsonl(&chome.join("projects"), &id));
    }
    // Guess from the dir the provider actually ran in. A worktree worker's
    // CC_DIR is the repo root while claude runs (and writes its transcript)
    // under cc_cwd, the worktree. Guessing from CC_DIR alone found the root's
    // project dir, several unrelated transcripts, and returned None, so every
    // worktree worker with no recorded conversation id had no Translate.
    let project_dir = [cc_cwd.trim(), wd.as_str()]
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| chome.join("projects").join(project_name(b)))
        .find(|d| d.is_dir())
        .unwrap_or_else(|| chome.join("projects").join(project_name(&wd)));
    let Ok(rd) = std::fs::read_dir(&project_dir) else {
        return None;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .filter_map(|p| {
            p.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| (t, p))
        })
        .collect();
    files.sort_by_key(|e| std::cmp::Reverse(e.0));
    if files.is_empty() {
        return None;
    }
    if files.len() == 1 {
        return Some(files[0].1.clone());
    }
    // Exclude conversations claimed by SIBLING sessions; only a single
    // unclaimed candidate may be returned (shared-workdir bleed guard).
    //
    // Hoisted above the title match (AMUX-2612): it used to guard only the
    // single-unclaimed fallback below, so a session could still be handed a
    // conversation another session's meta EXPLICITLY claims, purely because a
    // stale display name matched. That is the reported incident — session
    // `amux` renamed from `amux-rust`, its live transcript still titled
    // 'amux-rust', so a lane by that name would resolve to `amux`'s own
    // conversation and every file `amux` edited was reported as "also edited
    // by amux-rust" on a clean self-authored commit. A name is a label; a meta
    // claim is a decision, and the decision outranks the label.
    // From the shared claim cache: building this set here parsed every
    // worker's meta file on each lookup, 1173 of goal_keeper's 2131 samples
    // in a 30 s profile at 235 workers (Mac cpu RCA 20261211-021148).
    let owned: std::collections::BTreeSet<String> = conversation_claims()
        .into_iter()
        .filter(|(_, lane)| lane != name)
        .map(|(cid, _)| cid)
        .collect();
    for (_, jf) in &files {
        if jf
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| owned.contains(s))
            .unwrap_or(false)
        {
            continue;
        }
        if transcript_display_name(jf).as_deref() == Some(name) {
            return Some(jf.clone());
        }
    }
    let unclaimed: Vec<&PathBuf> = files
        .iter()
        .map(|(_, p)| p)
        .filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| !owned.contains(s))
                .unwrap_or(true)
        })
        .collect();
    if unclaimed.len() == 1 {
        Some(unclaimed[0].clone())
    } else {
        // Once per session per process: transcript readers run on every sweep.
        static AMBIGUOUS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        let first = AMBIGUOUS
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
            .lock()
            .map(|mut s| s.insert(name.to_string()))
            .unwrap_or(false);
        if first {
            tracing::warn!(session = %name, dir = %project_dir.display(), measured = true,
                n_considered = files.len(), unclaimed = unclaimed.len(),
                verdict = "transcript_ambiguous",
                "no recorded conversation id and the project-dir guess is ambiguous; transcript readers (Translate, history) see nothing");
        }
        None
    }
}

/// All `rollout-*.jsonl` files under `~/.codex/sessions`, newest first.
/// Codex nests them `YYYY/MM/DD/`; the walk is depth-bounded (3) so it cannot
/// wander, and `session_jsonl_path`'s "newest mtime wins" discipline is applied
/// the same way here.
pub(super) fn codex_rollout_files() -> Vec<(std::time::SystemTime, PathBuf)> {
    // Codex writes to the OS home (`~/.codex`), NOT amux's `home()` (`~/.amux`);
    // the two differ and the first cut pointed at `~/.amux/.codex`, so every
    // resolution missed, which the debug trace in `codex_transcript_events`
    // surfaced immediately (ethos rule 4). Same `$HOME`-based path shape as
    // `claude_home()`.
    let root = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".codex/sessions");
    let mut out: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    fn walk(dir: &Path, depth: usize, out: &mut Vec<(std::time::SystemTime, PathBuf)>) {
        if depth > 3 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, depth + 1, out);
            } else if p
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.starts_with("rollout-") && s.ends_with(".jsonl"))
                .unwrap_or(false)
            {
                if let Some(t) = p.metadata().ok().and_then(|m| m.modified().ok()) {
                    out.push((t, p));
                }
            }
        }
    }
    walk(&root, 0, &mut out);
    out.sort_by_key(|e| std::cmp::Reverse(e.0));
    out
}

/// Identity carried by a rollout's first `session_meta` row.
///
/// `cwd` alone is not an identity: several workers routinely share one
/// checkout.  Keep the rollout's own start timestamp with it so the fallback
/// resolver can associate it with the worker life that created it instead of
/// assigning the newest sibling rollout to every worker in that directory.
pub(super) fn rollout_identity(path: &Path) -> Option<(String, f64)> {
    // Only the immutable session_meta header is cached, never turn events.
    // Checking uniqueness must cover the full population (an 80-file cutoff
    // can hide the other candidate), but fleet readers need not reopen every
    // historical header for every worker. Unreadable headers are not cached: a newborn
    // rollout may still be writing its first line.
    type IdentityCache =
        std::collections::HashMap<PathBuf, (std::time::Instant, Option<(String, f64)>)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<IdentityCache>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Ok(c) = cache.lock() {
        if let Some((at, identity)) = c.get(path) {
            if at.elapsed().as_secs() < 30 {
                return identity.clone();
            }
        }
    }
    let Ok(f) = std::fs::File::open(path) else {
        return None;
    };
    let mut reader = std::io::BufReader::new(f);
    let mut line = String::new();
    use std::io::BufRead;
    reader.read_line(&mut line).ok()?;
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
        return None;
    }
    // A spawned agent shares the cwd and may start in the same window, but
    // its turn boundaries describe that agent, never the worker's main turn.
    let identity = if v.pointer("/payload/source").is_some_and(Value::is_object) {
        None
    } else {
        let cwd = normalize_work_dir(v.pointer("/payload/cwd").and_then(|c| c.as_str())?);
        let started = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso8601)?;
        Some((cwd, started))
    };
    if let Ok(mut c) = cache.lock() {
        c.retain(|_, (at, _)| at.elapsed().as_secs() < 30);
        c.insert(
            path.to_path_buf(),
            (std::time::Instant::now(), identity.clone()),
        );
    }
    identity
}

pub(super) const CODEX_ROLLOUT_START_WINDOW_S: f64 = 15.0 * 60.0;
pub(super) const CODEX_ROLLOUT_EARLY_GRACE_S: f64 = 30.0;

/// Pick a rollout only when this worker life's startup window is unambiguous.
/// The bounded window accommodates startup
/// pickers (the live ATE-42 specimen created its rollout six minutes after
/// `last_started`). Nearness is not ownership: AMUX-4220 had two workers
/// starting together, and both selected the same sibling's completed turn.
pub(super) fn rollout_for_worker_start<'a>(
    files: &'a [(std::time::SystemTime, PathBuf)],
    cwd: &str,
    started: f64,
) -> Result<Option<&'a PathBuf>, Vec<&'a PathBuf>> {
    if cwd.is_empty() || started <= 0.0 {
        return Ok(None);
    }
    let candidates: Vec<_> = files
        .iter()
        .filter_map(|(_, path)| {
            let (rollout_cwd, rollout_started) = rollout_identity(path)?;
            let delta = rollout_started - started;
            (rollout_cwd == cwd
                && (-CODEX_ROLLOUT_EARLY_GRACE_S..=CODEX_ROLLOUT_START_WINDOW_S).contains(&delta))
            .then_some(path)
        })
        .collect();
    if candidates.len() > 1 {
        return Err(candidates);
    }
    Ok(candidates.first().copied())
}

/// Map a codex/ollama worker to its live Codex rollout file: a recorded
/// session-id claim first (deterministic: the id is the filename UUID), then a
/// bounded `CC_DIR + worker start` association. `None` when nothing matches,
/// which makes the caller fall back to the raw terminal (never a sibling's
/// transcript).
pub(crate) fn codex_rollout_path(name: &str) -> Option<PathBuf> {
    let cfg = parse_env(name);
    let meta = load_meta(name);
    let runtime_cwd = meta_str(&meta, "cc_cwd");
    let wd = if runtime_cwd.trim().is_empty() {
        work_dir_of(&cfg)
    } else {
        runtime_cwd
    };
    let sid = meta_str(&meta, "codex_session_id");
    let files = codex_rollout_files();
    if files.is_empty() {
        return None;
    }
    // 1. session-id claim: the id is embedded in the filename, so this is a
    //    string match, no file read.
    if !sid.is_empty() {
        if let Some((_, p)) = files.iter().find(|(_, p)| {
            p.file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.contains(&sid))
                .unwrap_or(false)
        }) {
            return Some(p.clone());
        }
        // A missing explicit identity is not permission to borrow a sibling.
        warn_codex_rollout_unresolved(name, "claimed_rollout_missing", &[], &sid);
        return None;
    }
    // 2. Worker-life match. `cwd + newest` cross-linked every worker sharing
    //    a checkout: an active sibling made an idle prompt read WORKING.  A
    //    worker start is the second independent coordinate available before
    //    Codex has given us a durable thread id, so use it and decline to guess
    //    outside the bounded startup window.
    let started = meta_i64(&meta, "last_started") as f64;
    let matched = match rollout_for_worker_start(&files, &wd, started) {
        Ok(path) => path.cloned(),
        Err(candidates) => {
            warn_codex_rollout_unresolved(name, "ambiguous_worker_rollout", &candidates, "");
            None
        }
    };
    // Adopt the deterministic fallback once. Without this receipt every
    // subsequent poll repeats a best-effort cwd/time join, and a restart or a
    // new same-directory worker can change which transcript/status stream the
    // old worker appears to own. The rollout itself carries the durable UUID;
    // persist it as soon as the two-coordinate fallback resolves it.
    if sid.is_empty() {
        if let Some((path, rollout_id)) = matched
            .as_ref()
            .and_then(|path| rollout_session_id(path).map(|id| (path, id)))
        {
            update_meta(name, &[("codex_session_id", json!(rollout_id))]);
            tracing::warn!(
                target: "status_truth",
                session = name,
                codex_session_id = %rollout_id,
                rollout = %path.display(),
                measured = true,
                n_considered = 1,
                verdict = "codex_rollout_identity_adopted",
                "Codex rollout fallback resolved one worker generation and persisted its exact identity"
            );
        }
    }
    matched
}

pub(super) fn warn_codex_rollout_unresolved(name: &str, verdict: &str, candidates: &[&PathBuf], claim: &str) {
    let now = crate::config::now_f64();
    let key = format!("codex-rollout-resolution:{name}:{verdict}");
    if crate::log_dedupe::first_this_bucket(&key, crate::log_dedupe::hour_bucket(now)) {
        let files: Vec<_> = candidates.iter().filter_map(|p| p.file_name()).collect();
        tracing::warn!(target: "status_truth", session = name, verdict,
            measured = true, n_considered = candidates.len(), candidates = ?files,
            codex_session_id = claim,
            "Codex rollout ownership unresolved; refusing a guessed status/transcript; record the worker's proven codex_session_id (AMUX-4220)");
    }
}

pub(super) fn rollout_session_id(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(f);
    let mut line = String::new();
    use std::io::BufRead;
    reader.read_line(&mut line).ok()?;
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    value
        .pointer("/payload/session_id")
        .or_else(|| value.pointer("/payload/id"))
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
}

/// The latest structured Codex turn boundary recorded in a rollout file.
///
/// Codex does not expose Claude-style start/stop hooks, but its rollout is an
/// append-only event stream with the same semantics: `task_started` opens a
/// turn, while `task_complete` and `turn_aborted` close it. This is stronger
/// evidence than tmux's `window_activity`, which does not advance for Codex's
/// alternate-screen TUI on some tmux builds (the live `amux-testing-e2e`
/// specimen stayed `idle` for an entire multi-minute turn while the pane
/// visibly said `Working`).
#[derive(Clone, Debug)]
pub(crate) struct CodexTurnSignal {
    pub state: String,
    pub ts: f64,
    /// Newest turn-scoped provider event, not merely the opening boundary.
    /// An active boundary without this heartbeat can survive a crashed/stuck
    /// parent forever; bounded freshness distinguishes that fossil from a
    /// model/tool turn which is still producing events.
    pub heartbeat_ts: f64,
    pub boundary: String,
    pub rollout_file: Option<String>,
}

pub(super) fn codex_turn_signal_from_events(lines: &[Value]) -> Option<CodexTurnSignal> {
    let mut latest = None;
    for event in lines {
        let top = event.get("type").and_then(Value::as_str).unwrap_or("");
        let nested = event
            .pointer("/payload/type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let boundary = match (top, nested) {
            ("turn.started", _) => Some(("active", "turn.started")),
            ("event_msg", "task_started") => Some(("active", "task_started")),
            ("turn.completed", _) => Some(("idle", "turn.completed")),
            ("event_msg", "task_complete") => Some(("idle", "task_complete")),
            ("turn.aborted", _) => Some(("idle", "turn.aborted")),
            ("event_msg", "turn_aborted") => Some(("idle", "turn_aborted")),
            _ => None,
        };
        let turn_id = event
            .pointer("/payload/turn_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_turn_activity = top == "response_item"
            || (top == "event_msg"
                && matches!(nested, "item_started" | "item_completed" | "token_count"));
        if boundary.is_none() && !is_turn_activity {
            continue;
        }
        let Some(ts) = event
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis() as f64 / 1000.0)
        else {
            continue;
        };
        if let Some((state, boundary)) = boundary {
            latest = Some(CodexTurnSignal {
                state: state.into(),
                ts,
                heartbeat_ts: ts,
                boundary: boundary.into(),
                rollout_file: None,
            });
            continue;
        }
        // Long Codex turns can push task_started outside the bounded tail.
        // Turn-scoped item/token events are provider-owned proof that the turn
        // is alive now; they reconstruct an active edge without trusting the
        // TUI's long-lived Working footer.
        if is_turn_activity {
            match latest.as_mut() {
                Some(signal) if signal.state == "active" => signal.heartbeat_ts = ts,
                Some(signal) if !turn_id.is_empty() && ts > signal.ts => {
                    *signal = CodexTurnSignal {
                        state: "active".into(),
                        ts,
                        heartbeat_ts: ts,
                        boundary: "turn_activity".into(),
                        rollout_file: None,
                    };
                }
                None if !turn_id.is_empty() => {
                    latest = Some(CodexTurnSignal {
                        state: "active".into(),
                        ts,
                        heartbeat_ts: ts,
                        boundary: "turn_activity".into(),
                        rollout_file: None,
                    });
                }
                _ => {}
            }
        }
    }
    latest
}

/// Resolve one Codex/ollama worker's latest structured turn state.
///
/// A bounded tail keeps the fleet poll cheap. Turn-complete is always the
/// final lifecycle event of an idle rollout; while a very long live turn can
/// push its start outside the tail, its continuing event writes still leave
/// the pane/activity fallback available rather than inventing an idle claim.
pub(crate) fn codex_rollout_turn_signal(name: &str) -> Option<CodexTurnSignal> {
    let provider = provider_of(&parse_env(name));
    if !matches!(provider.as_str(), "codex" | "ollama") {
        return None;
    }
    let path = codex_rollout_path(name)?;
    let mut signal = codex_turn_signal_from_events(&iter_jsonl_tail(&path, 32_000_000))?;
    signal.rollout_file = path.file_name().map(|p| p.to_string_lossy().into_owned());
    if matches!(signal.boundary.as_str(), "turn_aborted" | "turn.aborted") {
        let now = chrono::Utc::now().timestamp() as f64;
        let key = format!("codex-turn-aborted:{name}:{}", signal.ts);
        if crate::log_dedupe::first_this_bucket(&key, crate::log_dedupe::hour_bucket(now)) {
            tracing::warn!(
                target: "status_truth",
                session = name,
                rollout = %path.display(),
                boundary = %signal.boundary,
                boundary_ts = signal.ts,
                verdict = "interrupted_turn_is_terminal",
                "Codex rollout interruption closed the active turn; prompt is safe to report idle"
            );
        }
    }
    Some(signal)
}

/// A codex/ollama worker's transcript as the uniform [`TranscriptEvent`] model
/// (AMUX-3201 slice 1). Reads a bounded tail of the rollout so a long session
/// stays cheap, parses it via the shared `opencode::events` projection, and
/// keeps the last `max_events` so the client renders the live end of the
/// conversation, not megabytes of history.
pub(super) fn codex_transcript_events(
    name: &str,
    max_events: usize,
) -> Option<Vec<crate::opencode::events::TranscriptEvent>> {
    let Some(path) = codex_rollout_path(name) else {
        // Self-announcing (ethos rule 4): a codex/ollama worker whose rollout
        // can't be resolved returns an EMPTY transcript that looks identical to
        // "the worker hasn't spoken yet". Trace it so "why is my codex
        // transcript blank" is answerable from ~/.amux/logs, not a guess.
        tracing::debug!(
            session = %name,
            "codex/ollama transcript: no rollout file resolved (cwd/session-id miss); peek falls back to raw terminal"
        );
        return None;
    };
    let lines = iter_jsonl_tail(&path, 4_000_000);
    let mut evs = crate::opencode::events::codex_rollout_transcript(&lines);
    if evs.len() > max_events {
        evs = evs.split_off(evs.len() - max_events);
    }
    Some(evs)
}

// ---------------------------------------------------------------------------
// Markdown → ANSI transcript renderer (py:5675-5957). Fail-safe: any panic
// risk is avoided structurally; the table renderer clamps widths.
// ---------------------------------------------------------------------------

pub(super) const MD_BASE: &str = "\x1b[39m";

pub(super) fn md_inline(s: &str) -> String {
    use std::sync::OnceLock;
    static CODE: OnceLock<regex::Regex> = OnceLock::new();
    static BOLD1: OnceLock<regex::Regex> = OnceLock::new();
    static BOLD2: OnceLock<regex::Regex> = OnceLock::new();
    let code = CODE.get_or_init(|| regex::Regex::new(r"`([^`\n]+)`").unwrap());
    let bold1 = BOLD1.get_or_init(|| regex::Regex::new(r"\*\*([^*\n]+?)\*\*").unwrap());
    let bold2 = BOLD2.get_or_init(|| regex::Regex::new(r"__([^_\n]+?)__").unwrap());
    let s = code.replace_all(s, format!("\x1b[38;5;153m$1{MD_BASE}").as_str());
    let s = bold1.replace_all(&s, "\x1b[1m$1\x1b[22m");
    let s = bold2.replace_all(&s, "\x1b[1m$1\x1b[22m");
    // Italic (Python uses lookarounds the regex crate lacks); the simple
    // single-star form is rare in transcripts — bold/code carry the weight.
    s.into_owned()
}

pub(super) fn md_table_sep_re() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"^\s*\|?\s*:?-{2,}:?\s*(?:\|\s*:?-{2,}:?\s*)+\|?\s*$").unwrap()
    })
}

pub(super) fn md_render_table(block: &[&str], max_width: usize) -> String {
    fn cells(row: &str) -> Vec<String> {
        let mut r = row.trim();
        r = r.strip_prefix('|').unwrap_or(r);
        r = r.strip_suffix('|').unwrap_or(r);
        r.split('|').map(|c| c.trim().to_string()).collect()
    }
    fn strip_md(s: &str) -> String {
        let re1 = cached_re!(r"`([^`]+)`");
        let re2 = cached_re!(r"\*\*([^*]+)\*\*");
        let re3 = cached_re!(r"__([^_]+)__");
        let s = re1.replace_all(s, "$1");
        let s = re2.replace_all(&s, "$1");
        re3.replace_all(&s, "$1").into_owned()
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    rows.push(cells(block[0]).iter().map(|c| strip_md(c)).collect());
    for r in &block[2..] {
        rows.push(cells(r).iter().map(|c| strip_md(c)).collect());
    }
    let ncol = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if ncol == 0 {
        return block.join("\n");
    }
    for r in rows.iter_mut() {
        r.resize(ncol, String::new());
    }
    let natural: Vec<usize> = (0..ncol)
        .map(|ci| {
            rows.iter()
                .map(|r| r[ci].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let avail = std::cmp::max(ncol * 6, max_width.saturating_sub(3 * ncol + 1));
    let mut widths = natural.clone();
    let mut guard = 0;
    while widths.iter().sum::<usize>() > avail && guard < 10000 {
        guard += 1;
        let mx = (0..ncol).max_by_key(|c| widths[*c]).unwrap();
        if widths[mx] <= 6 {
            break;
        }
        widths[mx] -= 1;
    }
    for w in widths.iter_mut() {
        if *w == 0 {
            *w = 1;
        }
    }
    fn wrap_cell(text: &str, w: usize) -> Vec<String> {
        if text.is_empty() {
            return vec![String::new()];
        }
        let mut out = Vec::new();
        let mut line = String::new();
        for word in text.split_whitespace() {
            let wl = word.chars().count();
            if line.is_empty() {
                if wl <= w {
                    line = word.to_string();
                } else {
                    for chunk in word.chars().collect::<Vec<_>>().chunks(w) {
                        out.push(chunk.iter().collect());
                    }
                }
            } else if line.chars().count() + 1 + wl <= w {
                line.push(' ');
                line.push_str(word);
            } else {
                out.push(std::mem::take(&mut line));
                if wl <= w {
                    line = word.to_string();
                } else {
                    for chunk in word.chars().collect::<Vec<_>>().chunks(w) {
                        out.push(chunk.iter().collect());
                    }
                }
            }
        }
        if !line.is_empty() {
            out.push(line);
        }
        if out.is_empty() {
            out.push(String::new());
        }
        out
    }
    let render_row = |cs: &[String], header: bool| -> String {
        let wrapped: Vec<Vec<String>> =
            (0..ncol).map(|ci| wrap_cell(&cs[ci], widths[ci])).collect();
        let h = wrapped.iter().map(|w| w.len()).max().unwrap_or(1);
        let mut out = Vec::new();
        for k in 0..h {
            let mut parts = Vec::new();
            for (ci, cellw) in wrapped.iter().enumerate() {
                let seg = cellw.get(k).cloned().unwrap_or_default();
                let pad = format!(
                    "{}{}",
                    seg,
                    " ".repeat(widths[ci].saturating_sub(seg.chars().count()))
                );
                if header && !seg.is_empty() {
                    parts.push(format!("\x1b[1m{pad}\x1b[22m"));
                } else {
                    parts.push(pad);
                }
            }
            out.push(format!("\u{2502} {} \u{2502}", parts.join(" \u{2502} ")));
        }
        out.join("\n")
    };
    let bar = |l: char, m: char, r: char| -> String {
        let mid: Vec<String> = widths.iter().map(|w| "\u{2500}".repeat(w + 2)).collect();
        format!("{l}{}{r}", mid.join(&m.to_string()))
    };
    let mut res = vec![
        bar('\u{250c}', '\u{252c}', '\u{2510}'),
        render_row(&rows[0], true),
        bar('\u{251c}', '\u{253c}', '\u{2524}'),
    ];
    for r in &rows[1..] {
        res.push(render_row(r, false));
    }
    res.push(bar('\u{2514}', '\u{2534}', '\u{2518}'));
    res.join("\n")
}

thread_local! {
    /// Columns the READER can see, for laying out markdown tables (The owner
    /// 2026-09-24: "render peek view to be optimized for the screen, tables,
    /// wrapping ... but do not hide / delete shit"). Tables used to be laid
    /// out 100 wide whatever the screen, so a phone got a sideways-scrolling
    /// box. Set only around a synchronous render (see
    /// `render_session_transcript_at`); cells WRAP to fit, never truncate.
    pub(super) static MD_TABLE_COLS: std::cell::Cell<usize> = const { std::cell::Cell::new(100) };
}

pub(super) fn md_to_ansi(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let header_re = cached_re!(r"^(#{1,6})\s+(.*)$");
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let ln = lines[i];
        if ln.trim().starts_with('|')
            && ln.matches('|').count() >= 2
            && i + 1 < lines.len()
            && md_table_sep_re().is_match(lines[i + 1])
        {
            let mut blk = vec![ln, lines[i + 1]];
            let mut j = i + 2;
            while j < lines.len()
                && lines[j].trim().starts_with('|')
                && lines[j].matches('|').count() >= 2
            {
                blk.push(lines[j]);
                j += 1;
            }
            // Transcript prose is indented two columns under its marker.
            let cols = MD_TABLE_COLS.with(|c| c.get()).saturating_sub(2).max(24);
            out.push(md_render_table(&blk, cols));
            i = j;
            continue;
        }
        // A FENCED CODE BLOCK, syntax-coloured like Claude Code's terminal.
        // The fences stay (dimmed) and every code line is printed.
        if let Some(lang) = ln.trim_start().strip_prefix("```") {
            let mut j = i + 1;
            while j < lines.len() && !lines[j].trim_start().starts_with("```") {
                j += 1;
            }
            let code = &lines[i + 1..j];
            out.push(format!("\x1b[38;5;240m{ln}\x1b[39m"));
            match crate::highlight::syntax_for_token(lang)
                .and_then(|s| crate::highlight::highlight_block(code, s))
            {
                Some(col) => out.extend(col.into_iter().map(|c| format!("{c}\x1b[39m"))),
                None => out.extend(code.iter().map(|c| format!("\x1b[38;5;153m{c}\x1b[39m"))),
            }
            if j < lines.len() {
                out.push(format!("\x1b[38;5;240m{}\x1b[39m", lines[j]));
            }
            i = j + 1;
            continue;
        }
        if let Some(c) = header_re.captures(ln) {
            out.push(format!("\x1b[1m{}\x1b[22m", md_inline(&c[2])));
            i += 1;
            continue;
        }
        out.push(md_inline(ln));
        i += 1;
    }
    out.join("\n")
}

pub(super) fn user_echo_ansi(txt: &str) -> String {
    format!(
        "\x1b[38;5;239m\x1b[48;5;237m\u{276f} \x1b[38;5;231m{}\x1b[39m\x1b[49m",
        txt.replace('\n', "\n  ")
    )
}

pub(super) fn tool_brief(inp: &Value) -> String {
    let Some(obj) = inp.as_object() else {
        return String::new();
    };
    for k in [
        "command",
        "file_path",
        "path",
        "pattern",
        "query",
        "url",
        "prompt",
        "description",
        "old_string",
    ] {
        if let Some(v) = obj.get(k).and_then(|v| v.as_str()) {
            // IN FULL (The owner 2026-09-24: "do not hide / delete shit"). This cut
            // every command to 90 characters plus an ellipsis, so the history
            // could not show what a worker actually ran. Continuation lines are
            // indented under the call; the reader's screen does the wrapping.
            let v = v.trim();
            if !v.is_empty() {
                return v.replace('\n', "\n    ");
            }
        }
    }
    String::new()
}

pub(super) fn tool_result_text(content: &Value) -> String {
    match content {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|x| {
                if let Some(s) = x.as_str() {
                    Some(s.to_string())
                } else if x["type"] == json!("text") {
                    x["text"].as_str().map(|s| s.to_string())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

/// py:5833 _render_session_transcript — clean ANSI render of the JSONL tail.
/// The worker's most recent FULL assistant message, text only — no tool calls,
/// no thinking blocks, no UI chrome. This is what read-aloud sends (owner:
/// "read the most recent full message from the worker ... be intelligent about
/// what to send"): the last assistant turn that actually SAID something, taken
/// from the STRUCTURED transcript rather than a scrape of the rendered pane
/// (which carries spinners and "✻ Churned for 2m" status lines that must never
/// be read aloud). Reuses the same `session_jsonl_path` + `iter_jsonl_tail` the
/// transcript renderer uses, so it cannot disagree with it about where the
/// transcript is or how it is parsed (D1: a real interface, not a scrape).
pub(super) fn last_codex_assistant_text(events: Vec<crate::opencode::events::TranscriptEvent>, max_chars: usize) -> String {
    events.into_iter().rev().find_map(|event| match event {
        crate::opencode::events::TranscriptEvent::Assistant { text } => Some(text),
        _ => None,
    }).unwrap_or_default().chars().take(max_chars).collect()
}

pub(crate) fn last_assistant_message(name: &str, max_chars: usize) -> String {
    last_assistant_message_at(name, max_chars).0
}

/// [`last_assistant_message`] and when it was written (the transcript row's
/// RFC 3339 `timestamp`), so a reader can tell a current reply from an old
/// one. `None` when the transcript does not say (a Codex rollout).
pub(crate) fn last_assistant_message_at(name: &str, max_chars: usize) -> (String, Option<String>) {
    if matches!(provider_of(&parse_env(name)).as_str(), "codex" | "ollama") {
        let text = last_codex_assistant_text(codex_transcript_events(name, 400).unwrap_or_default(), max_chars);
        if text.is_empty() {
            tracing::debug!(session = name, measured = true, n_considered = 1,
                verdict = "codex_last_message_empty", "no assistant text in the resolved Codex rollout");
        }
        return (text, None);
    }
    let Some(path) = session_jsonl_path(name) else {
        return (String::new(), None);
    };
    let mut last = String::new();
    let mut at = None;
    for o in iter_jsonl_tail(&path, 5_000_000) {
        if o["type"].as_str() != Some("assistant") {
            continue;
        }
        let Some(msg) = o.get("message").and_then(|m| m.as_object()) else {
            continue;
        };
        let blocks: Vec<Value> = match msg.get("content") {
            Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
            Some(Value::Array(a)) => a.clone(),
            _ => continue,
        };
        let mut parts: Vec<String> = Vec::new();
        for b in &blocks {
            // text only — skip tool_use, tool_result, thinking.
            if b["type"].as_str() == Some("text") {
                let t = b["text"].as_str().unwrap_or("").trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
            }
        }
        // iter_jsonl_tail is chronological, so overwriting ends on the LAST
        // assistant turn that had text. A turn that was pure tool_use/thinking
        // (no text block) is skipped rather than blanking the result.
        if !parts.is_empty() {
            last = parts.join("\n\n");
            at = o["timestamp"].as_str().map(str::to_string);
        }
    }
    (last.chars().take(max_chars).collect(), at)
}

pub(super) fn render_session_transcript(name: &str, max_chars: usize) -> String {
    render_session_transcript_at(name, max_chars, 100)
}

/// The transcript with markdown tables laid out for a reader `cols` wide.
/// Synchronous on purpose: the width lives in a thread-local, which is only
/// sound when nothing awaits between setting and restoring it.
pub(super) fn render_session_transcript_at(name: &str, max_chars: usize, cols: usize) -> String {
    // MEMOISED PER TRANSCRIPT VERSION. Rendering now includes syntax colouring,
    // so repeat reads of an unchanged transcript (every open, every refresh)
    // reuse the last result. The key is the file's identity and size/mtime
    // plus the requested width, so any append or a different screen re-renders.
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    type Key = (std::path::PathBuf, u64, std::time::SystemTime, usize, usize);
    static MEMO: OnceLock<Mutex<HashMap<String, (Key, String)>>> = OnceLock::new();
    let cols = cols.clamp(24, 400);
    let key: Option<Key> = session_jsonl_path(name).and_then(|p| {
        let m = std::fs::metadata(&p).ok()?;
        Some((p, m.len(), m.modified().ok()?, max_chars, cols))
    });
    let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(k) = &key {
        if let Some((mk, text)) = memo.lock().ok().and_then(|m| m.get(name).cloned()) {
            if &mk == k {
                return text;
            }
        }
    }
    let prev = MD_TABLE_COLS.with(|c| c.replace(cols));
    let out = render_session_transcript_inner(name, max_chars);
    MD_TABLE_COLS.with(|c| c.set(prev));
    if let (Some(k), Ok(mut m)) = (key, memo.lock()) {
        m.insert(name.to_string(), (k, out.clone()));
    }
    out
}

pub(super) fn render_session_transcript_inner(name: &str, max_chars: usize) -> String {
    let Some(path) = session_jsonl_path(name) else {
        return String::new();
    };
    let max_read = std::cmp::max(max_chars * 5, 5_000_000) as u64;
    // COLLAPSED, LIKE THE TERMINAL (owner, 2026-10-08: "the copy is more
    // verbose in amux peek", "our peek output is still convoluted"). Claude
    // Code draws a tool run as one "Ran N shell commands" line and never shows
    // reasoning; for an alternate-screen pane this re-render is the peek's
    // history, so it draws the same. A normal-screen pane skips it entirely
    // (tmux scrollback, history_source "tmux-scrollback").
    render_transcript_records(iter_jsonl_tail(&path, max_read), max_chars, true)
}

/// Emit one line for a run of consecutive tool calls, the way Claude Code's own
/// terminal does ("Ran 2 shell commands"), and reset the run (AMUX-5017).
///
/// Extracted so the flush happens identically at both call sites — before prose
/// and at the end of the records — rather than being written twice and drifting.
/// A run of zero emits nothing.
pub(super) fn flush_tool_run(out: &mut Vec<String>, run: &mut usize, names: &mut Vec<String>) {
    if *run == 0 {
        names.clear();
        return;
    }
    let plural = if *run == 1 { "" } else { "s" };
    // "shell command" only when every call in the run was Bash, which is what
    // the terminal says. A mixed run gets the neutral word rather than a wrong
    // specific one.
    let what = if names.len() == 1 && names[0] == "Bash" {
        format!("shell command{plural}")
    } else {
        format!("tool call{plural}")
    };
    out.push(format!("\x1b[38;5;246mRan {run} {what}\x1b[0m"));
    *run = 0;
    names.clear();
}

/// `collapse_tools` is the DENSITY, and it belongs to the caller rather than to
/// this function (AMUX-5017).
///
/// The peek pane is read beside Claude Code's own terminal, which collapses a
/// run of tool calls into "Ran 2 shell commands" and shows every prose message.
/// This renderer printed the tool name, its argument and up to six output lines
/// per call, so the same window held the bash detail and far less conversation.
/// The owner, comparing the two: "looks like our amux has different content than
/// amux raw in terminal ... we should only classify messages and color code
/// based on message type."
///
/// The DETAIL views want the opposite, and their tests say so: the codex
/// history page asserts it contains `exec_command`, `Actual tool output` and
/// `fixture completed`, and the subagent view exists to show what a subagent
/// did. Collapsing in the shared renderer broke all four of those tests, which
/// is what established that this is a per-caller choice and not a bug in the
/// renderer.
/// Remove the harness envelopes Claude Code injects into a conversation, and
/// say whether anything of the message survived (AMUX-5017).
///
/// ONE function, TWO callers, because there were two code paths and only one of
/// them stripped. A `queued_command` attachment renders through
/// `user_echo_ansi` and had no strip at all, so 598 of 706 attachment prompts
/// in one live transcript carried a raw `<task-notification>` block straight
/// into the peek pane — displayed with the `❯` prompt glyph, which is why it
/// read as something a human typed. Measured on this lane 2026-09-23.
///
/// The message-content path stripped correctly the whole time (280 of 280),
/// which is what made this hard to see: every test of the mechanism passed.
pub(super) fn strip_harness_envelopes(text: &str) -> String {
    let sysrem = cached_re!(r"(?s)<system-reminder>.*?</system-reminder>");
    let tasknote = cached_re!(r"(?s)<task-notification>.*?</task-notification>");
    let caveat = cached_re!(r"(?s)<local-command-caveat>.*?</local-command-caveat>");
    let out = sysrem.replace_all(text, "");
    let out = tasknote.replace_all(&out, "");
    let out = caveat.replace_all(&out, "");
    // A message delivered as a paste (amux pastes whenever the worker is
    // mid-turn) is recorded by Claude Code wrapped in <pasted_content id="..">
    // ... </pasted_content id="..">. The wrapper is transport, not what was
    // sent, so the tags go and the text stays (owner, 2026-10-09: "we still
    // have this pasted content thing"; 3f8b8961 fixed only the dashboard's
    // live highlighter, not this transcript render).
    let paste_tag = cached_re!(r"</?pasted_content\b[^>]*>");
    let out = paste_tag.replace_all(&out, "");
    out.trim().to_string()
}

#[cfg(test)]
pub(super) mod conversation_claims_cache {
    use super::*;

    /// The claim set behind the shared-workdir bleed guard is cached (Mac cpu
    /// RCA 20261211-021148). A sibling's claim saved through update_meta must
    /// still take effect on the very next lookup, not 5 s later.
    #[test]
    fn a_sibling_claim_is_seen_on_the_next_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        std::env::set_var("HOME", dir.path());
        std::fs::create_dir_all(sessions_dir()).unwrap();
        let wd = dir.path().join("work");
        std::fs::create_dir_all(&wd).unwrap();
        let project = claude_home().join("projects").join(project_name(&wd.to_string_lossy()));
        std::fs::create_dir_all(&project).unwrap();
        let (x, y) = ("0000c1a1-1111-4222-8333-00000000000a", "0000c1a1-1111-4222-8333-00000000000b");
        for c in [x, y] {
            std::fs::write(project.join(format!("{c}.jsonl")), "{}\n").unwrap();
        }
        for n in ["claims-a", "claims-b"] {
            std::fs::write(env_path(n), format!("CC_DIR={}\n", wd.display())).unwrap();
        }
        // An unrelated claim, so the cached set is non-empty (an empty set is
        // never served from the cache).
        std::fs::write(env_path("claims-c"), format!("CC_DIR={}\n", dir.path().display())).unwrap();
        update_meta("claims-c", &[("cc_conversation_id", json!("0000c1a1-1111-4222-8333-00000000000c"))]);
        assert_eq!(session_jsonl_path("claims-a"), None, "two unclaimed transcripts: ambiguous");
        update_meta("claims-b", &[("cc_conversation_id", json!(x))]);
        assert_eq!(
            session_jsonl_path("claims-a"),
            Some(project.join(format!("{y}.jsonl"))),
            "b's claim on x leaves y as a's only candidate"
        );
        assert_eq!(conversation_claims().get(x).map(String::as_str), Some("claims-b"));
    }
}

#[cfg(test)]
pub(super) mod peek_history_is_verbatim {
    //! The owner, 2026-09-24: "i dont want all the text parsing of output i want
    //! amux to display everything". Peek's history is a re-render of the
    //! provider transcript, and it was dropping or synthesizing content in six
    //! places. Measured across 12 recent transcripts before this change:
    //! 21,793 `thinking` blocks dropped, every `tool_result` dropped under
    //! peek's collapse (29,306), tool output clipped to 6 lines of 200 chars,
    //! and every visible system notice ("Conversation compacted") dropped.
    //!
    //! Rule: never drop conversation, never synthesize it, only classify it.
    use serde_json::json;

    fn render(records: Vec<serde_json::Value>) -> String {
        crate::backend::adapter::strip_ansi(&super::render_transcript_records(
            records, usize::MAX, false,
        ))
    }

    #[test]
    fn a_pasted_message_shows_its_text_without_the_paste_wrapper() {
        let out = render(vec![json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "text", "text": "<pasted_content id=\"ed64\">\nlooks like `@mxp-gs12` stopped?\n</pasted_content id=\"ed64\">"}]}})]);
        assert!(out.contains("looks like `@mxp-gs12` stopped?"), "{out}");
        assert!(!out.contains("pasted_content"), "the wrapper must not render:\n{out}");
        let queued = render(vec![json!({"type": "attachment", "attachment": {"type": "queued_command",
            "prompt": "<pasted_content id=\"9\">ship it</pasted_content>"}})]);
        assert!(queued.contains("ship it") && !queued.contains("pasted_content"), "{queued}");
    }

    #[test]
    fn a_long_tool_result_arrives_whole_not_clipped_to_six_lines() {
        let body: Vec<String> = (1..=20).map(|n| format!("line {n:02} {}", "x".repeat(300))).collect();
        let out = render(vec![json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "content": body.join("\n")}]}})]);
        for n in 1..=20 {
            assert!(out.contains(&format!("line {n:02}")), "line {n} of 20 was dropped:\n{out}");
        }
        assert!(!out.contains("more line"), "the `+N more lines` clip is back:\n{out}");
        assert!(out.contains(&"x".repeat(300)), "a 300-char line was clipped to 200");
    }

    #[test]
    fn thinking_is_shown_and_classified_rather_than_dropped() {
        let out = render(vec![json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "the reasoning that used to vanish"}]}})]);
        assert!(out.contains("the reasoning that used to vanish"), "thinking dropped:\n{out}");
        assert!(out.contains('\u{2234}'), "thinking must carry its own classification mark:\n{out}");
    }

    #[test]
    fn a_system_notice_with_text_is_shown_and_a_metric_without_text_is_not() {
        let out = render(vec![
            json!({"type": "system", "subtype": "compact_boundary", "content": "Conversation compacted"}),
            json!({"type": "system", "subtype": "turn_duration", "durationMs": 885627}),
            json!({"type": "mode", "mode": "default"}),
        ]);
        assert!(out.contains("Conversation compacted"), "a visible system notice was dropped:\n{out}");
        // THE NEGATIVE HALF IS LOAD-BEARING: without it, rendering everything,
        // including ~90k bookkeeping records, would pass the assertion above.
        assert!(!out.contains("885627"), "a metric record leaked into the conversation:\n{out}");
        assert!(!out.contains("default"), "Claude Code state bookkeeping leaked in:\n{out}");
    }

    #[test]
    fn an_unknown_block_type_is_named_rather_than_disappearing() {
        let out = render(vec![json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "image", "source": {}}]}})]);
        assert!(out.contains("[image]"), "an unknown block vanished:\n{out}");
    }

    /// Timing on a real transcript: AMUX_BENCH_JSONL=<path> cargo test ... -- --ignored
    #[test]
    #[ignore]
    fn bench_render_real_transcript() {
        let Some(p) = crate::environment::process("AMUX_BENCH_JSONL") else { return };
        let path = std::path::PathBuf::from(p);
        for pass in 0..3 {
            let t = std::time::Instant::now();
            let out = super::render_transcript_records(super::iter_jsonl_tail(&path, 5_000_000), 120_000, false);
            let colored = out.matches("\x1b[38;2;").count();
            eprintln!("pass {pass}: {:?} chars={} coloured_spans={colored}", t.elapsed(), out.chars().count());
        }
    }

    #[test]
    fn peeks_own_entry_point_draws_like_the_terminal() {
        // Superseded 2026-09-24's full-detail choice: side by side with the
        // pane, the full detail read as a different, more verbose terminal.
        let src = crate::api::session_verbs::SOURCE;
        let i = src.find("fn render_session_transcript_inner(").expect("entry point");
        let body = &src[i..i + 1200];
        assert!(body.contains("max_chars, true)"), "peek history must collapse like the terminal:\n{body}");
        let dense = super::render_transcript_records(vec![
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "private reasoning"},
                {"type": "text", "text": "Checking the logs."}]}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}]}}),
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "content": "a.txt"}]}}),
        ], usize::MAX, true);
        let plain = crate::backend::adapter::strip_ansi(&dense);
        assert!(plain.contains("Checking the logs."), "{plain}");
        assert!(plain.contains("Ran 1 shell command"), "{plain}");
        assert!(!plain.contains("private reasoning"), "the terminal hides reasoning: {plain}");
        assert!(!plain.contains("a.txt"), "the terminal hides tool output in a run: {plain}");
    }
}

#[cfg(test)]
pub(super) mod closed_terminal_tests {
    use serde_json::json;

    #[test]
    fn a_closed_terminal_shows_commands_as_typed_and_not_the_lines_that_closed_it() {
        let sys = |c: &str| json!({"type": "system", "subtype": "local_command", "content": c});
        let t = super::render_transcript_records(vec![
            sys("<command-name>/rename</command-name>\n<command-message>rename</command-message>\n<command-args>u-go-thru</command-args>"),
            sys("<local-command-stdout>Session renamed to: u-go-thru</local-command-stdout>"),
            sys("<command-name>/model</command-name>\n<command-args>opus</command-args>"),
            sys("<local-command-stdout>Set model to Opus</local-command-stdout>"),
            sys("Conversation compacted"),
        ], 10_000, true);
        let t = crate::backend::adapter::strip_ansi(&t);
        assert!(!t.contains('<') && !t.contains("rename"), "{t}");
        assert!(t.contains("/model opus") && t.contains("Set model to Opus") && t.contains("Conversation compacted"), "{t}");
    }

    #[test]
    fn only_the_exit_question_is_answered() {
        assert!(super::exit_question_open("Background work is running\n 1. Exit and stop tasks\n 3. Stay\nenter to confirm · esc to cancel"));
        assert!(!super::exit_question_open("It said: Background work is running"));
    }
}

pub(super) fn render_transcript_records(
    records: Vec<Value>,
    max_chars: usize,
    collapse_tools: bool,
) -> String {
    let mut out: Vec<String> = Vec::new();
    // Consecutive tool activity, counted and flushed as one line. See the
    // "tool_use" arm below for why (AMUX-5017).
    let mut tool_run: usize = 0;
    let mut tool_names: Vec<String> = Vec::new();
    // The three envelope regexes now live in `strip_harness_envelopes`, which
    // both the attachment path and the message path call.
    let cmd_re = cached_re!(r"(?s)<command-name>(.*?)</command-name>");
    let arg_re = cached_re!(r"(?s)<command-args>(.*?)</command-args>");
    let out_re = cached_re!(r"(?s)<local-command-stdout>(.*?)</local-command-stdout>");
    for o in records {
        let t = o["type"].as_str().unwrap_or("");
        // Claude persists messages consumed mid-turn as queued attachments,
        // not user records. Queue enqueue/dequeue records are bookkeeping;
        // only the consumed attachment is a conversation message.
        if t == "attachment" && o["attachment"]["type"].as_str() == Some("queued_command") {
            // SAME STRIP AS THE MESSAGE PATH. A queued attachment is where
            // the harness's own notifications arrive, and this branch rendered
            // them verbatim under the `❯` glyph (AMUX-5017).
            let prompt = strip_harness_envelopes(o["attachment"]["prompt"].as_str().unwrap_or(""));
            if !prompt.is_empty() {
                out.push(user_echo_ansi(&prompt));
                out.push(String::new());
            }
            continue;
        }
        // SYSTEM NOTICES ARE CONVERSATION WHEN THEY HAVE TEXT. Measured across
        // 12 recent transcripts: `compact_boundary` ("Conversation compacted"),
        // `informational`, `scheduled_task_fire`, `local_command` and
        // `model_refusal_fallback` all carry a human-readable `content` that the
        // terminal shows, and this renderer dropped every one. `turn_duration`
        // and `stop_hook_summary` are metrics with no `content`. So the rule is
        // the presence of text, not a list of subtypes that will go stale.
        if t == "system" {
            if let Some(text) = o["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                // A slash command is recorded as tags; show it as it was typed.
                // The lines amux types to close a terminal are not conversation.
                if text.contains("<command-name>") || text.contains("<local-command-stdout>") {
                    let tag = |re: &regex::Regex| re.captures(text).map(|c| c[1].trim().to_string()).unwrap_or_default();
                    let (cmd, arg, said) = (tag(cmd_re), tag(arg_re), tag(out_re));
                    let own = matches!(cmd.as_str(), "/rename" | "/exit") || said.starts_with("Session renamed to:");
                    if !own && !(cmd.is_empty() && said.is_empty()) {
                        flush_tool_run(&mut out, &mut tool_run, &mut tool_names);
                        if !cmd.is_empty() {
                            out.push(user_echo_ansi(format!("{cmd} {arg}").trim()));
                        }
                        if !said.is_empty() {
                            out.push(format!("\x1b[38;5;246m  \u{23bf}  {}\x1b[0m", said.replace('\n', "\n     ")));
                        }
                        out.push(String::new());
                    }
                    continue;
                }
                flush_tool_run(&mut out, &mut tool_run, &mut tool_names);
                out.push(format!("\x1b[38;5;180m\u{2139} {}\x1b[0m", text.replace('\n', "\n  ")));
                out.push(String::new());
            }
            continue;
        }
        // Everything else (`mode`, `last-prompt`, `atis-latch`, `queue-operation`,
        // `file-history-*`, `cost-state` ...) is Claude Code's own state
        // bookkeeping. None of it is conversation and none of it reaches the
        // terminal, so rendering it would bury the conversation, not reveal it.
        if t != "user" && t != "assistant" {
            continue;
        }
        let Some(msg) = o.get("message").and_then(|m| m.as_object()) else {
            continue;
        };
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let blocks: Vec<Value> = match msg.get("content") {
            Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
            Some(Value::Array(a)) => a.clone(),
            _ => continue,
        };
        for b in blocks {
            let bt = b["type"].as_str().unwrap_or("");
            match bt {
                "text" => {
                    let mut txt = b["text"].as_str().unwrap_or("").trim().to_string();
                    if txt.is_empty() {
                        continue;
                    }
                    if role == "user" {
                        if txt.contains("<system-reminder>")
                            || txt.contains("<task-notification>")
                            || txt.contains("<local-command-caveat>")
                            || txt.contains("<pasted_content")
                        {
                            // The SAME function the attachment branch calls, so
                            // the two paths cannot drift apart again.
                            txt = strip_harness_envelopes(&txt);
                            if txt.is_empty() {
                                continue;
                            }
                        }
                        let m_cmd = cmd_re.captures(&txt);
                        let m_out = out_re.captures(&txt);
                        if m_cmd.is_some() || m_out.is_some() {
                            if let Some(mc) = &m_cmd {
                                let mut cmd_line = mc[1].trim().to_string();
                                if !cmd_line.is_empty() {
                                    if let Some(ma) = arg_re.captures(&txt) {
                                        let a = ma[1].trim();
                                        if !a.is_empty() {
                                            cmd_line = format!("{cmd_line} {a}");
                                        }
                                    }
                                    out.push(user_echo_ansi(&cmd_line));
                                }
                            }
                            if let Some(mo) = &m_out {
                                let body = mo[1].trim();
                                if !body.is_empty() {
                                    for (k, ln) in body.split('\n').enumerate() {
                                        let prefix = if k == 0 { "  \u{23bf}  " } else { "     " };
                                        out.push(format!(
                                            "\x1b[38;5;246m{}{}\x1b[0m",
                                            prefix,
                                            ln.trim_end()
                                        ));
                                    }
                                }
                            }
                            out.push(String::new());
                            continue;
                        }
                        out.push(user_echo_ansi(&txt));
                    } else {
                        let body = md_to_ansi(&txt).replace('\n', "\n  ");
                        flush_tool_run(&mut out, &mut tool_run, &mut tool_names);
                        out.push(format!("\x1b[38;5;231m\u{23fa}\x1b[39m {body}\x1b[0m"));
                    }
                    out.push(String::new());
                }
                // TOOL ACTIVITY IS COUNTED, NOT TRANSCRIBED (AMUX-5017).
                //
                // The owner, comparing peek against the same lane's terminal:
                // "looks like our amux has different content than amux raw in
                // terminal ... we should only classify messages and color code
                // based on message type."
                //
                // The terminal collapses a run of tool calls into one line,
                // "Ran 2 shell commands", and shows every prose message. This
                // renderer printed the tool name, its argument, and up to six
                // lines of output per call — so the same window held the bash
                // detail and far less of the conversation. Nothing was missing;
                // it was crowded out, which reads as missing.
                //
                // The run is flushed when prose arrives or the records end, so
                // the count spans exactly what the terminal counts.
                "tool_use" if collapse_tools => {
                    tool_run += 1;
                    let nm = b["name"].as_str().unwrap_or("tool").to_string();
                    if !tool_names.contains(&nm) {
                        tool_names.push(nm);
                    }
                }
                "tool_result" if collapse_tools => {}
                "tool_use" => {
                    let nm = b["name"].as_str().unwrap_or("tool");
                    let arg = tool_brief(&b["input"]);
                    let suffix = if arg.is_empty() {
                        String::new()
                    } else {
                        format!("({arg})")
                    };
                    out.push(format!(
                        "\x1b[38;5;114m\u{23fa}\x1b[39m \x1b[1m{nm}\x1b[0m{suffix}"
                    ));
                }
                "tool_result" => {
                    // AN EDIT IS SHOWN AS ITS DIFF, the way Claude Code draws it
                    // (The owner 2026-09-24, with a screenshot of numbered red/green
                    // rows). The transcript records every Edit's exact hunks in
                    // `toolUseResult.structuredPatch`, and a Write's content, so
                    // this is the same information the terminal had, coloured by
                    // the file's syntax. A failed call keeps its raw error text.
                    let tur = &o["toolUseResult"];
                    if b["is_error"].as_bool() != Some(true) {
                        let fp = tur["filePath"].as_str().unwrap_or("");
                        if let Some(lines) = crate::highlight::render_structured_patch(fp, &tur["structuredPatch"]) {
                            out.extend(lines);
                            continue;
                        }
                        if tur["type"].as_str() == Some("create") {
                            if let Some(content) = tur["content"].as_str() {
                                out.extend(crate::highlight::render_written_file(fp, content));
                                continue;
                            }
                        }
                    }
                    let raw = tool_result_text(&b["content"]);
                    let mut rlines: Vec<&str> = raw.split('\n').map(|l| l.trim_end()).collect();
                    while rlines.first().map(|l| l.trim().is_empty()).unwrap_or(false) {
                        rlines.remove(0);
                    }
                    while rlines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
                        rlines.pop();
                    }
                    // EVERY LINE, FULL WIDTH. This used to keep six lines of at
                    // most 200 characters and print `… +N more lines`, so peek
                    // showed less than the tool produced. Verbatim history
                    // (owner, 2026-09-24) means nothing is dropped.
                    for (k, ln) in rlines.iter().enumerate() {
                        let prefix = if k == 0 { "  \u{23bf}  " } else { "     " };
                        out.push(format!("\x1b[38;5;246m{prefix}{ln}\x1b[0m"));
                    }
                }
                // THINKING WAS THE LARGEST SILENT LOSS: 21,793 blocks across
                // 12 recent transcripts, dropped by the `_ => {}` arm that used
                // to be here. Classified and dimmed so it reads as reasoning,
                // never as something the assistant said.
                // The terminal never shows reasoning; the peek's dense mode
                // matches it (owner, 2026-10-08: "our peek output is still
                // convoluted"). Detail views keep it.
                "thinking" if collapse_tools => {}
                "thinking" => {
                    let th = b["thinking"].as_str().unwrap_or("").trim();
                    if !th.is_empty() {
                        flush_tool_run(&mut out, &mut tool_run, &mut tool_names);
                        out.push(format!("\x1b[2;3m\u{2234} {}\x1b[0m", th.replace('\n', "\n  ")));
                        out.push(String::new());
                    }
                }
                // Any other block type is NAMED rather than dropped, so a new
                // one surfaces instead of disappearing (image, fallback, ...).
                other => {
                    if !other.is_empty() {
                        out.push(format!("\x1b[38;5;246m[{other}]\x1b[0m"));
                    }
                }
            }
        }
    }
    flush_tool_run(&mut out, &mut tool_run, &mut tool_names);
    let mut text = out.join("\n").trim_matches('\n').to_string();
    if text.chars().count() > max_chars {
        let chars: Vec<char> = text.chars().collect();
        text = chars[chars.len() - max_chars..].iter().collect();
        if let Some(nl) = text.find('\n') {
            if nl > 0 {
                text = text[nl + 1..].to_string();
            }
        }
    }
    text
}

// ---------------------------------------------------------------------------
// Flag-string helpers (py:22390-22614): shlex-equivalent split/quote, model /
// effort / yolo manipulation. split_flags errs on unbalanced quotes exactly
// where Python's shlex raises ValueError (the "don't wipe the user's flags"
// contract).
// ---------------------------------------------------------------------------

pub const SESSION_PROVIDERS: [&str; 8] = [
    "claude", "codex", "gemini", "iterm2", "ollama", "grok", "muse", "opencode",
];
pub(super) const PROVIDER_YOLO_FLAGS: [&str; 4] = [
    "--dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
    "--yolo",
    // OpenCode's auto-approve is the boolean `--auto` (see provider_yolo_flag).
    // It is in this list so yolo DETECTION (is_yolo_enabled, the dashboard
    // badge) and STRIP (toggle-off) treat it like every other provider's flag.
    "--auto",
];
pub(super) const VALID_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

pub(super) fn split_flags(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(x @ ('"' | '\\' | '$' | '`')) => cur.push(x),
                            Some(x) => {
                                cur.push('\\');
                                cur.push(x);
                            }
                            None => return Err("No closing quotation".into()),
                        },
                        Some(x) => cur.push(x),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(x) => {
                    in_word = true;
                    cur.push(x);
                }
                None => return Err("No escaped character".into()),
            },
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

/// POSIX single-quote escaping (shlex.quote parity).
pub(crate) fn sh_quote(s: &str) -> String {
    // A leading `=` is quoted: zsh reads a bare `=name` as "path of command name"
    // and fails, and every exact tmux target (`=amux-<worker>`) starts with one.
    if !s.is_empty()
        && !s.starts_with('=')
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b'/' | b'=' | b':' | b'@' | b'%' | b'+' | b','
                )
        })
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub(super) fn shell_quote_flags(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    match split_flags(s) {
        Ok(tokens) => tokens
            .iter()
            .map(|t| sh_quote(t))
            .collect::<Vec<_>>()
            .join(" "),
        Err(_) => sh_quote(s),
    }
}

pub(super) fn strip_token_from_flags(flags: &str, flag: &str) -> Result<String, String> {
    if flags.is_empty() {
        return Ok(String::new());
    }
    let tokens = split_flags(flags)?;
    let eq_form = format!("{flag}=");
    let mut filtered = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if t == flag {
            // Value-aware: consume the next token as this flag's value only
            // when it is not itself a flag. Stripping a boolean flag (e.g.
            // --dangerously-skip-permissions) must never eat its neighbour —
            // that would silently delete an unrelated flag (found while fixing
            // the duplicate --model incident, 2026-08-09).
            if i + 1 < tokens.len() && !tokens[i + 1].starts_with('-') {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if t.starts_with(&eq_form) {
            i += 1;
            continue;
        }
        filtered.push(t.clone());
        i += 1;
    }
    Ok(filtered
        .iter()
        .map(|t| sh_quote(t))
        .collect::<Vec<_>>()
        .join(" "))
}

pub(super) fn strip_model_from_flags(flags: &str) -> Result<String, String> {
    strip_token_from_flags(flags, "--model")
}

/// Flag names present in a flags string: `--x v` and `--x=v` both yield `--x`.
pub(super) fn flag_names(flags: &str) -> Vec<String> {
    let Ok(tokens) = split_flags(flags) else {
        return Vec::new();
    };
    tokens
        .iter()
        .filter(|t| t.starts_with('-'))
        .map(|t| t.split('=').next().unwrap_or(t).to_string())
        .collect()
}

/// Defaults are defaults: any flag name the session (CC_FLAGS), the resume
/// choreography (session_flag) or the caller (extra_flags) already carries is
/// stripped from CC_DEFAULT_FLAGS before assembly, so the session's value is
/// the only one on the command line.
///
/// Why (2026-08-09 incident): defaults.env carried `--model claude-opus-4-6`
/// and the naive concat produced `claude --model claude-opus-4-6 --model
/// claude-fable-5 ...` fleet-wide (Claude Code last-wins, so sessions ran the
/// right model by argument-ORDER luck, and any future reordering or a parser
/// that rejects duplicates flips every session's model silently). Generic by
/// token name — --model, --effort, --max-tokens, whatever defaults.env grows
/// next — session wins, never the default. Python has the same naive concat
/// (amux-server.py:24498); fixed right here per the port mandate.
pub(super) fn dedupe_default_flags(default_flags: &str, overrides: &[&str]) -> String {
    let mut out = default_flags.to_string();
    for src in overrides {
        for name in flag_names(src) {
            match strip_token_from_flags(&out, &name) {
                Ok(next) => out = next,
                // Malformed defaults: leave as-is; build_claude_cmd quotes the
                // raw string verbatim, same as before this dedupe existed.
                Err(_) => return out,
            }
        }
    }
    out
}

/// The value carried by `--name` in a flags string; `--name v` and `--name=v`
/// both. Empty when the flag is absent or the flags do not parse.
pub(super) fn flag_value(flags: &str, name: &str) -> String {
    let Ok(tokens) = split_flags(flags) else {
        return String::new();
    };
    let eq = format!("{name}=");
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] == name && i + 1 < tokens.len() {
            return tokens[i + 1].clone();
        }
        if let Some(v) = tokens[i].strip_prefix(&eq) {
            return v.to_string();
        }
        i += 1;
    }
    String::new()
}

pub(super) fn extract_model_from_flags(flags: &str) -> String {
    flag_value(flags, "--model")
}

pub(super) const MODEL_ID_MAX_LEN: usize = 100;

pub(crate) fn validate_model_name(value: &Value) -> Result<String, String> {
    let Some(s) = value.as_str() else {
        return Err("model must be a string".into());
    };
    let normalized = s.trim().to_string();
    if normalized.chars().count() > MODEL_ID_MAX_LEN {
        return Err(format!(
            "model name too long (max {MODEL_ID_MAX_LEN} chars)"
        ));
    }
    let re = cached_re!(r"^[A-Za-z0-9._:\[\]@/+][A-Za-z0-9._:\[\]@/+\-]*$");
    if !normalized.is_empty() && !re.is_match(&normalized) {
        return Err(
            "invalid model name (allowed: alphanumeric and ._:[]@/+-, no leading hyphen)".into(),
        );
    }
    Ok(normalized)
}

pub(super) fn validate_effort(value: &Value) -> Result<String, String> {
    let Some(s) = value.as_str() else {
        return Err("effort must be a string".into());
    };
    let normalized = s.trim().to_lowercase();
    if !normalized.is_empty() && !VALID_EFFORTS.contains(&normalized.as_str()) {
        return Err(format!(
            "invalid effort (allowed: {})",
            VALID_EFFORTS.join(", ")
        ));
    }
    Ok(normalized)
}

pub(super) fn codex_effort_from_flags(flags: &str) -> String {
    let Ok(tokens) = split_flags(flags) else {
        return String::new();
    };
    tokens
        .windows(2)
        .find(|pair| pair[0] == "-c" && pair[1].starts_with("model_reasoning_effort="))
        .and_then(|pair| pair[1].strip_prefix("model_reasoning_effort="))
        .unwrap_or_default()
        .to_string()
}

pub(super) fn set_effort_flag(provider: &str, flags: &str, effort: &str) -> Result<String, String> {
    let tokens = split_flags(flags)?;
    let mut filtered = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] == "--effort" {
            i += if i + 1 < tokens.len() && !tokens[i + 1].starts_with('-') {
                2
            } else {
                1
            };
            continue;
        }
        if tokens[i].starts_with("--effort=") {
            i += 1;
            continue;
        }
        if provider == "codex"
            && tokens[i] == "-c"
            && i + 1 < tokens.len()
            && tokens[i + 1].starts_with("model_reasoning_effort=")
        {
            i += 2;
            continue;
        }
        filtered.push(tokens[i].clone());
        i += 1;
    }
    let base = filtered
        .iter()
        .map(|t| sh_quote(t))
        .collect::<Vec<_>>()
        .join(" ");
    if effort.is_empty() {
        return Ok(base);
    }
    let effort_flag = if provider == "codex" {
        format!("-c model_reasoning_effort={effort}")
    } else {
        format!("--effort {effort}")
    };
    Ok(if base.is_empty() {
        effort_flag
    } else {
        format!("{base} {effort_flag}")
    })
}

/// The yolo flag a provider's BINARY accepts — so the arm is keyed on what
/// gets exec'd, not on the provider label.
///
/// `ollama` is codex (AMUX-4785). The launch arm below builds
/// `codex --oss --local-provider ollama --model <CC_MODEL>`, so an ollama
/// worker takes codex's spelling; the default arm handed it claude's, which
/// that binary never accepts. Found live switching the desktop worker: the
/// provider swap stripped `--dangerously-skip-permissions` and the next line
/// put the same flag straight back, a no-op that looks like a change.
///
/// It had broken nothing, and that is the reason to fix it rather than not.
/// The launch arm tests `PROVIDER_YOLO_FLAGS.iter().any(...)`, which matches
/// all three spellings, so the LAUNCH was right while the STORED value was
/// wrong and every CC_FLAGS-reading view reported claude's flag on a codex
/// process. Same divergence, same env var, as the `--model` WARN thirty lines
/// into the ollama arm.
///
/// `iterm2` stays on the default arm deliberately: it is not codex, and
/// nothing here measured what it takes.
pub(super) fn provider_yolo_flag(provider: &str) -> &'static str {
    match provider {
        "codex" | "ollama" => "--dangerously-bypass-approvals-and-sandbox",
        "gemini" | "muse" => "--yolo",
        // OpenCode has no skip-permissions flag; `--auto` auto-approves the
        // permissions that are not explicitly denied.
        "opencode" => "--auto",
        _ => "--dangerously-skip-permissions",
    }
}

pub(crate) fn provider_yolo_flag_pub(provider: &str) -> &'static str {
    provider_yolo_flag(provider)
}

pub(super) fn strip_provider_yolo_flags(flags: &str) -> String {
    if flags.is_empty() {
        return String::new();
    }
    let Ok(tokens) = split_flags(flags) else {
        let mut out = flags.to_string();
        for f in PROVIDER_YOLO_FLAGS {
            out = out.replace(f, "");
        }
        let re = cached_re!(r"--approval-mode(?:=|\s+)yolo\b");
        return re.replace_all(&out, "").trim().to_string();
    };
    let mut filtered = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if PROVIDER_YOLO_FLAGS.contains(&t.as_str()) {
            i += 1;
            continue;
        }
        if t == "--approval-mode" && i + 1 < tokens.len() && tokens[i + 1] == "yolo" {
            i += 2;
            continue;
        }
        if t == "--approval-mode=yolo" {
            i += 1;
            continue;
        }
        filtered.push(t.clone());
        i += 1;
    }
    filtered
        .iter()
        .map(|t| sh_quote(t))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Standing order (The owner 2026-08-11: "whenever idle, take care of any
/// non-terminal board task"): the board-drive continue-nudge is ON by
/// DEFAULT OFF. CC_AUTO_CONTINUE=1 opts a lane in. The owner, 2026-09-24:
/// "all new workers should have every board toggle disabled by default
/// except decompose onto board." Standing orders, auto-pickup and
/// auto-continue are all off unless explicitly enabled.
///
/// ONE predicate for the mechanism (board_drive) and the view
/// (/api/sessions `auto_continue`): a view that disagrees with the
/// mechanism it describes is worse than no view.
pub(crate) fn auto_continue_on(val: Option<&str>) -> bool {
    matches!(
        val.map(|v| v.trim().to_lowercase()).as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

/// Is a standing order live for this lane? Scoped worker > group > global,
/// with `CC_STANDING_ORDERS` as the master off-switch (AMUX-2930).
///
/// The owner, 2026-08-11: "I should be able to shut off standing orders like 'Hey
/// you have stuff in your to-do. Keep going.' … on the group, global, or
/// individual worker level … configurable but also obviously have defaults."
///
/// TWO LEVELS ON PURPOSE, and no more. `CC_STANDING_ORDERS=0` silences every
/// board-drive nudge at whatever scope it is set — one knob, the one to reach
/// for. The per-class keys (`CC_AUTO_PICKUP`, `CC_AUTO_CONTINUE`) stay for the
/// finer cut, and are checked only when the master has not already said no.
/// A third spelling would be a second way to express the same thing, which is
/// how the board keeps growing predicates that disagree.
///
/// DEFAULT IS OFF, at every level. The owner, 2026-09-24: "all new workers should
/// have every board toggle disabled by default except decompose onto board."
/// A worker opts in with CC_STANDING_ORDERS=1 at any scope.
pub fn standing_orders_on(lane: &str, key: &str) -> bool {
    standing_orders_on_in(&home(), lane, key)
}

/// The board's "Continue unfinished work" switch has its own key.
///
/// It used to write `CC_AUTO_CONTINUE`, which is also the legacy YOLO key
/// (`yolo_enabled`): ticking Continue on a worker's Board tab silently made it
/// auto-approve permission prompts, and turning YOLO off silently switched the
/// board's Continue off (found 2026-10-15 auditing the Board tab toggles).
/// Reads prefer the new key and fall back to the old one when it is unset, so
/// a worker configured before the split keeps its behaviour.
pub const BOARD_CONTINUE_KEY: &str = "CC_BOARD_CONTINUE";

pub fn board_continue_on(lane: &str) -> bool {
    board_continue_on_in(&home(), lane)
}

pub fn board_continue_on_in(home: &std::path::Path, lane: &str) -> bool {
    if !auto_continue_on(scoped_setting_in(home, lane, "CC_STANDING_ORDERS").as_deref()) {
        return false;
    }
    let v = scoped_setting_in(home, lane, BOARD_CONTINUE_KEY).or_else(|| scoped_setting_in(home, lane, "CC_AUTO_CONTINUE"));
    auto_continue_on(v.as_deref())
}

/// Same, over an explicit home — see [`scoped_setting_in`] for why.
pub fn standing_orders_on_in(home: &std::path::Path, lane: &str, key: &str) -> bool {
    if !auto_continue_on(scoped_setting_in(home, lane, "CC_STANDING_ORDERS").as_deref()) {
        return false;
    }
    auto_continue_on(scoped_setting_in(home, lane, key).as_deref())
}

/// THE predicate for "is this lane in YOLO mode". Public so the sessions
/// payload can serialize the very verdict the toggle acts on, instead of the
/// SPA re-deriving it — a view that re-derives a predicate drifts from it the
/// moment either side changes, and this one did.
///
/// The bug that made this public: the SPA computed its badge as
/// `flags.includes(skipPermissions) || !!s.auto_continue`, and `auto_continue`
/// in the payload is `standing_orders_on(...)`, which was DEFAULT-ON at every
/// level (now default-off as of 2026-09-24). So a lane with no skip-permissions
/// flag at all rendered a YOLO badge, and a worker sat blocked on "This command
/// requires approval" for 11 hours while its card claimed it would never stop.
///
/// Note the comment below already forbade exactly that, server-side, and was
/// right: the default-on nudge must never imply skip-permissions. The client
/// did it anyway, through a field carrying the default-on value. That is why
/// the fix is to SHARE the predicate rather than to restate it correctly in a
/// second place.
pub fn yolo_enabled(flags: &str, cc_auto_continue: Option<&str>) -> bool {
    PROVIDER_YOLO_FLAGS.iter().any(|f| flags.contains(f))
        || flags.contains("--approval-mode=yolo")
        || flags.contains("--approval-mode yolo")
        // The EXPLICIT flag, deliberately NOT auto_continue_on(): setting
        // CC_AUTO_CONTINUE=1 asks for a worker that never stops, which
        // implies skip-permissions. The DEFAULT-on nudge must not — routing
        // the default through here would flip the whole fleet to YOLO as a
        // side effect of a scheduling change.
        || matches!(cc_auto_continue, Some("1" | "true" | "yes"))
}

pub(super) fn is_yolo_enabled(flags: &str, cfg: &EnvFile) -> bool {
    yolo_enabled(flags, cfg.get("CC_AUTO_CONTINUE"))
}

pub(crate) fn default_model_for_provider(provider: &str) -> String {
    match provider {
        // The owner's own Codex config decides first (long-form-videos,
        // 2026-11-02): a pinned gpt-5.5 overrode `model = ...` in
        // ~/.codex/config.toml, and a ChatGPT login refuses gpt-5.5, so a
        // worker created with no model failed its first prompt.
        "codex" => codex_config_model().unwrap_or_else(|| "gpt-5.5".into()),
        "gemini" => "auto".into(),
        // Ollama runs via `codex --oss --local-provider ollama --model <model>`.
        "ollama" => crate::provider::static_providers::ollama_default_model(),
        "grok" => "grok-4.6".into(),
        // The catalog default (is_default/is_current) as of 1.0.3.
        "muse" => "muse-spark-1.3-contributor".into(),
        // OpenCode is PINNED, not left empty. Its own default is not something
        // amux can rely on: measured 2026-10-25, a worker on the agent's default
        // answered every ACP prompt with `503 Endpoint is unavailable`, while
        // `opencode/deepseek-v4.1-flash-free` completed a turn in 12s. One
        // constant, overridable per worker (`--model`, which always wins) and
        // fleet-wide (`AMUX_OPENCODE_MODEL`).
        "opencode" => crate::opencode::default_model(),
        _ => get_default_model(),
    }
}

/// The top-level `model` in Codex's own config (`$CODEX_HOME/config.toml`,
/// else `~/.codex/config.toml`), which `codex` itself uses when no `--model`
/// is given. A profile's or a provider table's `model` is not the default.
pub(crate) fn codex_config_model() -> Option<String> {
    let dir = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".codex")))?;
    codex_config_model_in(&std::fs::read_to_string(dir.join("config.toml")).ok()?)
}

pub(crate) fn codex_config_model_in(text: &str) -> Option<String> {
    let model = match text.parse::<toml::Table>() {
        Ok(t) => t.get("model").and_then(|v| v.as_str()).map(str::trim).filter(|m| !m.is_empty()).map(str::to_string),
        Err(e) => {
            tracing::warn!(verdict = "codex_config_unparsed", measured = false, error = %e,
                "codex config.toml did not parse; Codex workers fall back to amux's default model");
            None
        }
    };
    tracing::debug!(verdict = "codex_default_model", from_config = model.is_some(), measured = true, n_considered = 1,
        "resolved a Codex worker's default model");
    model
}

#[cfg(test)]
pub(super) mod codex_config_model_tests {
    #[test]
    fn the_owners_codex_config_model_is_the_default() {
        use super::codex_config_model_in as m;
        assert_eq!(m("model = \"gpt-6.1-sol\"\nmodel_reasoning_effort = \"xhigh\"\n").as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(m("[profiles.fast]\nmodel = \"o9\"\n"), None, "a profile's model is not the default");
        assert_eq!(m("model_reasoning_effort = \"xhigh\"\n"), None);
        assert_eq!(m("model = \"\"\n"), None);
        assert_eq!(m("model = [broken"), None);
    }
}

/// WHICH ENV KEY a provider's model lives in. One decision, so a reader and a
/// writer cannot pick different keys for the same fact.
///
/// Agent CLIs (claude/codex/gemini) take `--model X` on their command line, so
/// the model rides in CC_FLAGS. Ollama launches as
/// `codex --oss --local-provider ollama --model <CC_MODEL>` and never appends
/// CC_FLAGS at all, so its model lives in CC_MODEL and a `--model` sitting in
/// CC_FLAGS is inert — the ollama launch arm WARNs about exactly that shape.
///
/// `worker_model_env` (sessions_legacy.rs, AMUX-3182) already encodes this
/// convention for the CREATE path and has a positive-control test for it. This
/// is the same fact, reachable from the paths that EDIT an existing worker.
pub(super) fn model_lives_in_cc_model(provider: &str) -> bool {
    provider == "ollama"
}

/// Whether this provider's reasoning effort is decided by the MODEL rather than
/// by a `--effort` in CC_FLAGS.
///
/// The ollama arm builds its own `opts` and never appends CC_FLAGS. It sets
/// `-c model_reasoning_effort=<derived>` from `ollama_reasoning_effort(model)`,
/// because a model without the `thinking` capability hard-fails on every turn at
/// any other value (AMUX-4611: qwen3-coder:30b-65k, 32 occurrences of "does not
/// support thinking", exit 1, on each of `low`, `minimal` and OMITTED).
///
/// So a `--effort` written for one of these providers is inert, and restarting a
/// running worker to apply it is a teardown bought for no observable change
/// (AMUX-4729).
///
/// A SEPARATE PREDICATE FROM `model_lives_in_cc_model`, even though both answer
/// "ollama" today. They are different facts: one is where the model NAME is
/// stored, the other is who decides the reasoning effort. Collapsing them would
/// make the next provider that shares one and not the other silently wrong.
pub(super) fn effort_is_model_derived(provider: &str) -> bool {
    provider == "ollama"
}

/// The model a worker is configured for, read from wherever its provider keeps
/// it, falling back to the provider default.
///
/// THE VIEW AND THE LAUNCH MUST BOTH CALL THIS (ethos rule 1: a view shares the
/// predicate of the mechanism it describes). They did not, and for ollama they
/// disagreed in the silent direction: `configured_model` came from
/// `extract_model_from_flags(CC_FLAGS)` while the launch read CC_MODEL, so a
/// worker created the correct way — CC_MODEL set, no `--model` in CC_FLAGS —
/// ran its chosen model and reported the provider DEFAULT on its own row, with
/// nothing erroring (AMUX-4607).
/// Takes the two VALUES rather than an `EnvFile`, because the roster reads the
/// same env files through `config::parse_env_file`, a second parser returning a
/// map. A resolver bound to one parser's type is a resolver the other caller
/// cannot share, and not sharing it is what AMUX-4728 is (`fleet_roster`
/// resolved the model for the one provider nobody runs).
pub(crate) fn configured_model_for(provider: &str, cc_model: &str, cc_flags: &str) -> String {
    configured_model_with_default(
        provider,
        cc_model,
        cc_flags,
        &default_model_for_provider(provider),
    )
}

/// The same rule with the provider default supplied by the caller.
///
/// Split out for COST, not for taste: `default_model_for_provider` reaches
/// `get_default_model`, which reads `defaults.env` off disk on every call, and
/// `fleet_roster` resolves one row per worker. Folding the default in would
/// have made a 140-row table 140 file reads. The rule stays in one place; only
/// the expensive input is hoisted.
pub(super) fn configured_model_with_default(
    provider: &str,
    cc_model: &str,
    cc_flags: &str,
    provider_default: &str,
) -> String {
    let raw = if model_lives_in_cc_model(provider) {
        cc_model.trim().to_string()
    } else {
        extract_model_from_flags(cc_flags)
    };
    if raw.is_empty() {
        provider_default.to_string()
    } else {
        raw
    }
}

/// Route `model` into the env key `provider` actually launches from, clearing
/// the other one, and return the CC_FLAGS value to store.
///
/// `flags_no_model` must already have any `--model` stripped; everything else
/// in it (effort, yolo, caller flags) is preserved verbatim.
///
/// The CLEAR is half the job, not tidying. A worker swapped ollama -> claude
/// that kept its CC_MODEL would render as `claude / qwen3-coder:30b` in the
/// fleet table, which reads CC_MODEL with no provider test; and a worker
/// swapped INTO ollama that kept `--model` in CC_FLAGS would hit the inert-flag
/// WARN on every launch. One key set, one key cleared, decided in one place.
pub(crate) fn route_model_to_env(
    cfg: &mut EnvFile,
    provider: &str,
    model: &str,
    flags_no_model: &str,
) -> String {
    if model_lives_in_cc_model(provider) {
        cfg.set("CC_MODEL", model);
        return flags_no_model.to_string();
    }
    // Guarded, because `EnvFile::write` REPLAYS dirty keys onto a freshly
    // re-read file: an unconditional remove would record a deletion for a key
    // this session never had, and replay it over a value a concurrent writer
    // had set in between.
    if cfg.get("CC_MODEL").is_some() {
        cfg.remove("CC_MODEL");
    }
    if model.is_empty() {
        flags_no_model.to_string()
    } else if flags_no_model.is_empty() {
        format!("--model {model}")
    } else {
        format!("--model {model} {flags_no_model}")
    }
}

/// The base binary the LAUNCH BUILDER invokes for a provider — the first token
/// of the command the launch match below emits. This is the SINGLE SOURCE: the
/// launch arms build their command from it, and the `provider.launch_matches_adapter`
/// health invariant reads the SAME function, so the check cannot drift from the
/// launcher (the invariants module's same-source rule).
///
/// RR-0043 / AMUX-3153: ollama moved from a bare `ollama run` REPL to
/// `codex --oss --local-provider ollama`, but only the CLI and the provider
/// ADAPTER were migrated — the server launch arm was left on `ollama run` while
/// the adapter advertised hooks=true, so a dashboard-launched worker got a
/// hookless REPL and the capability report lied. Nothing joined the launcher to
/// the adapter to notice. Mapping the launch binary here, and asserting it
/// against the adapter, is what makes the next such divergence self-announce.
pub(super) fn startup_profile_command(home_dir: &std::path::Path, work_dir: &str) -> String {
    let mut command=String::new();
    for rc in [".zprofile", ".bash_profile", ".profile"] {
        let path=home_dir.join(rc);
        if path.exists() {
            command.push_str(&format!("source {} 2>/dev/null; ",sh_quote(&path.to_string_lossy())));
            break;
        }
    }
    command.push_str(&format!("cd {}; hash -r 2>/dev/null || true; ",sh_quote(work_dir)));
    command
}

pub fn launch_base_binary(provider: &str) -> &'static str {
    match provider {
        // ollama runs codex under the hood (`--oss --local-provider ollama`).
        "codex" | "ollama" => "codex",
        "muse" => "muse",
        "gemini" => "gemini",
        "grok" => "grok",
        // OpenCode CLI. Terminal-hosted in M0; the structured pump learns it
        // in M1 (crates/amux-server/src/opencode/).
        "opencode" => "opencode",
        // claude, iterm2, and anything unknown launch via build_claude_cmd,
        // whose default binary is `claude` (overridable by AMUX_CLAUDE_CMD).
        _ => "claude",
    }
}

/// Does this provider WRITE the Claude Code transcript that
/// [`transcript_evidence`] parses?
///
/// DERIVED from [`launch_base_binary`] rather than restated as a second list,
/// because the two answer the same question. `~/.claude/projects/*/<id>.jsonl`
/// is written by the `claude` CLI and by nothing else, so the provider whose
/// launch binary is `claude` is exactly the provider whose transcript that is.
/// A provider added to the launch match tomorrow gets the right answer here
/// with no second edit, which a parallel list could not promise.
///
/// AMUX-4788. The fallback had no provider test at all, so an ollama worker
/// answered `active_model: "claude-opus-5"` and 869,632 tokens out of its dead
/// pre-switch claude conversation, which `restart_for_swap` had stamped into
/// its meta and no swap ever cleared. Measured live on `desktop`, 2026-09-18.
/// The exposure is not only a stale pointer: `session_jsonl_path`'s last resort
/// is the single unclaimed conversation in the work dir, and ~/Dev/amux hosts
/// many lanes, so a non-claude worker could be handed a NEIGHBOUR's transcript
/// it never had any relationship to.
pub(super) fn writes_claude_transcript(provider: &str) -> bool {
    launch_base_binary(provider) == "claude"
}

/// Grok Build (`grok`) names a NEW conversation with `--session-id <uuid>`
/// and resumes with `--resume <id>`. `--session-id` is UUID-only — a ULID
/// is rejected — so generated ids are 8-4-4-4-12 hex, not Crockford.
///
/// `existing_session_id` is the stored `grok_session_id` (empty = first start).
/// `new_session_id` is used only on first start and must already be a UUID.
pub(crate) fn grok_launch_command(
    existing_session_id: &str,
    flags: &str,
    extra_flags: &str,
    default_model: &str,
    new_session_id: &str,
) -> String {
    let mut opts = String::new();
    if !flags.is_empty() {
        opts += &format!(" {}", shell_quote_flags(flags));
    }
    if !extra_flags.is_empty() {
        opts += &format!(" {}", shell_quote_flags(extra_flags));
    }
    if !opts.contains("--model") && !opts.contains("-m ") && !default_model.is_empty() {
        opts += &format!(" --model {}", shell_quote_flags(default_model));
    }
    if !existing_session_id.is_empty() {
        format!("grok --resume {}{opts}", sh_quote(existing_session_id))
    } else {
        format!("grok --session-id {}{opts}", sh_quote(new_session_id))
    }
}

/// Format 128 random bits (from ULID entropy) as a UUID string. The Grok
/// CLI accepts this shape for `--session-id` and rejects a raw ULID.
pub(crate) fn grok_new_session_id() -> String {
    let bytes = ulid::Ulid::new().to_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11],
        bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// OpenCode's interactive launch opts. Pure, so the launch contract is
/// testable without a tmux pane (muse_launch_command's precedent).
///
/// - `--standalone` ALWAYS: without it the TUI connects to the shared
///   background service (`opencode serve --service`), which loaded its config
///   — and therefore any per-worker OPENCODE_CONFIG_CONTENT instructions —
///   before this worker existed, so the composed scoped-context file never
///   reached the model. A private server reads the worker's own env, and
///   lanes stop sharing one service (session state included). Measured live
///   2026-10-16: the env pair was on the process but the marker was absent
///   from the model until --standalone was added.
/// - yolo normalizes to `--auto`; stale spellings never leak.
/// - Any `--model`/`-m` is STRIPPED, and that is load-bearing. OpenCode's TUI
///   accepts no model flag at all — measured 2026-10-25 on 2.1.4, `opencode
///   --help` lists only `--standalone/--server/--auto/--continue/--session/
///   --prompt`, and a `--model` on the command line makes the lane print
///   `ERROR Unrecognized flag: --model in command opencode` and never start
///   (a live worker did exactly that the moment this launch began appending
///   one). The model reaches OpenCode through the subcommands that accept it:
///   `run --model` and ACP's `session/set_config_option`, both on the
///   structured path. `OPENCODE_CONFIG_CONTENT` was measured NOT to reach
///   `run` on 2.1.4 — `{"model":"opencode-go/beam-free"}` was ignored while
///   `--model` on `run` switched — but on 2.2.0 the same env DOES change the
///   TUI's own model (footer went MiMo-V2.6-Flash -> DeepSeek V4 Pro, measured
///   2026-10-27), so the launch re-attaches the stripped value there instead of
///   letting it vanish: see [`opencode_config_content_with_model`].
pub(crate) fn opencode_launch_opts(flags: &str, extra_flags: &str) -> String {
    let mut oflags = flags.to_string();
    let oyolo = PROVIDER_YOLO_FLAGS.iter().any(|f| oflags.contains(f));
    if oyolo {
        oflags = strip_provider_yolo_flags(&oflags);
    }
    let mut raw = String::new();
    if !oflags.is_empty() {
        raw.push(' ');
        raw.push_str(&oflags);
    }
    if !extra_flags.is_empty() {
        raw.push(' ');
        raw.push_str(extra_flags);
    }
    let raw = drop_model_flags(&raw);
    let mut opts = if raw.trim().is_empty() {
        String::new()
    } else {
        format!(" {}", shell_quote_flags(raw.trim()))
    };
    if oyolo && !opts.contains("--auto") {
        opts += " --auto";
    }
    if !opts.contains("--standalone") {
        opts += " --standalone";
    }
    opts
}

/// Remove `--model X`, `--model=X` and `-m X` from a raw flags string.
///
/// Separate from [`strip_token_from_flags`] because that one returns a
/// SHELL-QUOTED string: feeding its output back through `shell_quote_flags`
/// quotes every token twice. Here the caller quotes once, at the end.
pub(super) fn drop_model_flags(raw: &str) -> String {
    let Ok(tokens) = split_flags(raw) else {
        // Unbalanced quoting: the string is not parseable as flags at all, so
        // the launch cannot strip selectively. Say so — silently passing a
        // `--model` through here is what breaks an opencode lane.
        tracing::warn!(
            flags = %raw,
            "opencode launch: flags are not parseable; --model/-m could not be stripped"
        );
        return raw.to_string();
    };
    let mut kept: Vec<String> = Vec::new();
    let mut dropped: Option<String> = None;
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let is_model = t == "--model" || t == "-m" || t.starts_with("--model=");
        if is_model {
            if t.starts_with("--model=") {
                i += 1;
            } else if i + 1 < tokens.len() && !tokens[i + 1].starts_with('-') {
                dropped = Some(format!("{} {}", t, tokens[i + 1]));
                i += 2;
            } else {
                dropped = Some(t.clone());
                i += 1;
            }
            continue;
        }
        kept.push(t.clone());
        i += 1;
    }
    if let Some(flag) = dropped {
        // Said out loud, because the flag is no longer on argv — and the log
        // must say where the value went, not just that it left. The launch
        // re-attaches it to OPENCODE_CONFIG_CONTENT (`opencode_model_routed`)
        // for the TUI, and the structured turns (run/ACP) take `--model`
        // themselves.
        tracing::warn!(
            flag = %flag,
            "opencode's TUI accepts no model flag; removed it from argv and re-attached it to the launch's OPENCODE_CONFIG_CONTENT (verdict=opencode_model_routed). The worker's structured (headless) turns still pass --model themselves"
        );
    }
    kept.join(" ")
}

/// The model an opencode worker was CREATED with, if any — from `CC_FLAGS` or
/// the caller's extra flags, both spellings (`--model x`, `--model=x`).
///
/// The half of the launch contract that used to be missing: [`drop_model_flags`]
/// takes the flag off argv (the TUI cannot parse it), and without this the
/// value simply vanished — the lane started, but never on the model its row
/// promised. This is where the value is picked back up.
pub(crate) fn opencode_model_from_flags(flags: &str, extra_flags: &str) -> Option<String> {
    let model = extract_model_from_flags(flags);
    let model = if model.is_empty() {
        extract_model_from_flags(extra_flags)
    } else {
        model
    };
    (!model.is_empty()).then_some(model)
}

/// Merge `model` into opencode's inline config (`OPENCODE_CONFIG_CONTENT`),
/// creating the object when the scoped-context channel produced none.
///
/// ONE env var, ONE writer: the launch already sets `OPENCODE_CONFIG_CONTENT`
/// for the worker's rules/instructions, and two `-e` pairs for the same key
/// would let the last one win — dropping either the model or the context.
///
/// Whether OpenCode acts on it is version- and path-dependent, and both
/// measurements are on record: 2.1.4's `run` ignored `{"model": ...}` while
/// `--model` on `run` switched (2026-10-25, the reason `drop_model_flags`
/// exists), whereas on 2.2.0 the TUI footer — the interactive lane's whole
/// model surface — changed from MiMo-V2.6-Flash to DeepSeek V4 Pro with this
/// env set and no flag at all (measured 2026-10-27). The key costs nothing to
/// set and is what the TUI actually reads, so the launch sets it and the WARN
/// in [`drop_model_flags`] still says what left argv.
pub(crate) fn opencode_config_content_with_model(existing: Option<&str>, model: &str) -> String {
    let mut value: serde_json::Value = existing
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    value["model"] = serde_json::Value::String(model.to_string());
    value.to_string()
}

/// Muse Code (`muse`) is the one provider whose session id amux CANNOT mint.
///
/// grok takes `--session-id <uuid>` on a new conversation, so the id is chosen
/// before the process exists and resume is trivial. Muse has no such flag:
/// `muse resume` accepts `--last` or an existing `<session-uuid>` and nothing
/// else, so a new run's id is knowable only AFTER it starts. `muse_pick_session`
/// is how amux learns it.
///
/// `--last` is the obvious shortcut and is WRONG here: it resolves to the most
/// recent session IN THE WORKSPACE, and amux lanes routinely share a CC_DIR, so
/// two workers on one repo would resume into each other's conversation. Storing
/// the real uuid is the only spelling that cannot cross lanes.
pub(crate) fn muse_launch_command(
    existing_session_id: &str,
    flags: &str,
    extra_flags: &str,
    default_model: &str,
) -> String {
    // Provider swaps and old generic yolo toggles may leave another binary's flag in
    // CC_FLAGS. Muse rejects Claude's flag, so normalize every yolo spelling at the
    // launch boundary as well as when configuration is written.
    let muse_yolo = yolo_enabled(flags, None) || yolo_enabled(extra_flags, None);
    if let Some(f) = PROVIDER_YOLO_FLAGS
        .iter()
        .find(|f| **f != "--yolo" && (flags.contains(*f) || extra_flags.contains(*f)))
    {
        tracing::warn!(
            stored_yolo_flag = %f,
            launched_yolo_flag = "--yolo",
            "muse worker carries a yolo flag muse does not accept; launch substitutes muse's flag"
        );
    }
    let flags = strip_provider_yolo_flags(flags);
    let extra_flags = strip_provider_yolo_flags(extra_flags);
    let mut opts = String::new();
    if !flags.is_empty() {
        opts += &format!(" {}", shell_quote_flags(&flags));
    }
    if !extra_flags.is_empty() {
        opts += &format!(" {}", shell_quote_flags(&extra_flags));
    }
    if !opts.contains("--model") && !opts.contains("-m ") && !default_model.is_empty() {
        opts += &format!(" --model {}", shell_quote_flags(default_model));
    }
    if muse_yolo {
        opts += " --yolo";
    } else if !opts.contains("--approval-mode") && !opts.contains("--disable-approval") {
        // Muse defaults to on-request even when the saved user settings say never.
        // Lanes have nobody at the composer to answer, so make the supported automatic
        // mode explicit on every launch while leaving the filesystem sandbox enabled.
        opts += " --approval-mode never";
    }
    // --trust-workspace, because A LANE HAS NOBODY TO ANSWER A PROMPT.
    //
    // On a workspace it has not seen before, muse stops on an interactive gate before the
    // model runs — "Trusting allows project-local skills, rules, hooks, and plugin config
    // to load ... 1 Trust and continue / 2 Quit". In a lane that prompt is answered by no
    // one: the pane sits on it, and `amux send` then delivers the task to the CHOOSER, not
    // to an agent. Observed as a muse worker that reported "not submitted — text is sitting
    // in the input box" while the pane had actually fallen back to a shell and run the
    // briefing as a command (`zsh: command not found: Reply`).
    //
    // Every lane amux starts is on a checkout amux created for it, so the trust decision is
    // already made by the act of dispatching the work; the prompt is asking a human who is
    // not there. Skills, rules and hooks load only under trust, so without this a muse lane
    // also cannot self-report — this is the other half of docs/provider-parity.md row 11.
    if !opts.contains("--trust-workspace") {
        opts += " --trust-workspace";
    }
    // MUSE_EXPERIMENTAL_PLUGINS=on because muse delivers hooks as a PLUGIN capability and
    // plugin loading is gated behind this flag in 1.0.3. Without it a session composes
    // `hooks=0` and self-reports nothing.
    //
    // NECESSARY BUT NOT YET SUFFICIENT, and the honest state is worth writing down rather
    // than discovering twice. Measured against 1.0.3-R2198.1 with a user-scope plugin
    // installed and its four hook capabilities approved:
    //   - `muse exec` (headless) FIRES them: SessionStart, UserPromptSubmit and Stop each ran
    //     and each reached amux (three HTTP 200s in the matching second).
    //   - the interactive TUI — which is what a lane actually runs — fires NOTHING, with
    //     plugins enabled AND the workspace trusted (`--trust-workspace`).
    // So this flag is the half amux controls, and TUI hook delivery is the half it does not.
    // Until that lands, a muse lane still falls back to scraping and docs/provider-parity.md
    // row 11 stays PARTIAL, not MET. Drop the flag when plugins leave experimental.
    let env = "MUSE_EXPERIMENTAL_PLUGINS=on ";
    if !existing_session_id.is_empty() {
        format!("{env}muse resume {}{opts}", sh_quote(existing_session_id))
    } else {
        format!("{env}muse{opts}")
    }
}

/// Root under which muse writes one directory per session,
/// `<data>/muse/sessions/YYYY/MM/DD/<uuid>/` (verified against 1.0.3-R2198.1).
pub(crate) fn muse_sessions_root() -> PathBuf {
    match std::env::var("XDG_DATA_HOME") {
        Ok(x) if !x.trim().is_empty() => PathBuf::from(x).join("muse").join("sessions"),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join(".local")
            .join("share")
            .join("muse")
            .join("sessions"),
    }
}

/// Every session id on disk, mapped to its directory. Directory names only —
/// this never opens a log, so it is cheap enough to run on every start.
pub(crate) fn muse_scan_sessions(
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, PathBuf> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(years) = std::fs::read_dir(root) else {
        return out;
    };
    for y in years.flatten() {
        let Ok(months) = std::fs::read_dir(y.path()) else {
            continue;
        };
        for m in months.flatten() {
            let Ok(days) = std::fs::read_dir(m.path()) else {
                continue;
            };
            for d in days.flatten() {
                let Ok(sessions) = std::fs::read_dir(d.path()) else {
                    continue;
                };
                for sd in sessions.flatten() {
                    let id = sd.file_name().to_string_lossy().into_owned();
                    if id.starts_with('.') || !sd.path().is_dir() {
                        continue;
                    }
                    out.insert(id, sd.path());
                }
            }
        }
    }
    out
}

/// The workspace a muse session recorded, from a BOUNDED prefix of its
/// `session.jsonl`. Bounded because that file reaches megabytes within a single
/// turn while `workspace_root` is written in the opening records; reading it
/// whole to find a value in the first page would make start cost scale with
/// transcript length. Both the plain and the backslash-escaped spelling are
/// accepted — the file carries records nested as escaped JSON strings.
pub(crate) fn muse_session_workspace(dir: &std::path::Path) -> Option<String> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(dir.join("session.jsonl")).ok()?;
    let mut buf = vec![0u8; 256 * 1024];
    let n = f.read(&mut buf).ok()?;
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    for (key, end) in [
        ("\"workspace_root\":\"", '"'),
        ("\\\"workspace_root\\\":\\\"", '\\'),
    ] {
        if let Some(i) = head.find(key) {
            let rest = &head[i + key.len()..];
            if let Some(j) = rest.find(end) {
                return Some(rest[..j].to_string());
            }
        }
    }
    None
}

/// Which of the sessions that appeared during launch belongs to this lane.
///
/// `new` is (session id, the workspace that session recorded, if any);
/// `work_dir` is the worker's CC_DIR.
///
/// IDENTITY COMES FROM THE DIFF, NOT FROM THE WORKSPACE. The first version of
/// this matched `workspace_root` against CC_DIR and rejected everything, which a
/// live launch caught and the unit tests could not: muse writes `workspace_root`
/// LAZILY — a freshly started session logs `"workspace_roots":[]` and only
/// records a root once it engages the workspace. At the instant amux finishes
/// launching, the field this keyed on does not exist yet. Verified against
/// 1.0.3-R2198.1, with and without `--workspace`.
///
/// So the before/after snapshot IS the identification: a session directory that
/// did not exist before this start and does now was created by this start. The
/// workspace only breaks TIES, and it can, because by the time two lanes race
/// the loser is usually an older session that has already recorded its root.
///
/// AMBIGUITY IS STILL REPORTED, NEVER GUESSED. When several sessions appear and
/// none can be attributed, picking the newest would be a coin flip that reads as
/// certainty, and a wrong id resumes a lane into another lane's conversation —
/// the exact failure `--last` was rejected for. `Err` means the caller stores
/// nothing and the next start opens a fresh conversation: recoverable, logged,
/// and never silently wrong.
pub(crate) fn muse_pick_session(
    new: &[(String, Option<String>)],
    work_dir: &str,
) -> Result<String, String> {
    if new.len() == 1 {
        return Ok(new[0].0.clone());
    }
    if new.is_empty() {
        return Err("no new muse session directory appeared during launch".into());
    }
    // Tie-break on the recorded workspace. Trailing slashes are trimmed on BOTH
    // sides: CC_DIR carries one (`/Users/x/projects/obrist/`) and muse records
    // none, so a naive `==` compares unequal strings for the same directory.
    let want = work_dir.trim_end_matches('/');
    let hits: Vec<&String> = new
        .iter()
        .filter(|(_, ws)| ws.as_deref().map(|w| w.trim_end_matches('/')) == Some(want))
        .map(|(id, _)| id)
        .collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => Err(format!(
            "{} new muse sessions appeared and none has recorded workspace_root={want} yet; \
             refusing to guess which is this lane",
            new.len()
        )),
        n => Err(format!(
            "{n} new muse sessions claim workspace_root={want}; refusing to guess which is this lane"
        )),
    }
}

#[cfg(test)]
pub(super) mod grok_launch_tests {
    use super::{grok_launch_command, grok_new_session_id, launch_base_binary, SESSION_PROVIDERS};

    #[test]
    fn grok_is_a_session_provider_and_launches_grok() {
        assert!(SESSION_PROVIDERS.contains(&"grok"));
        assert_eq!(launch_base_binary("grok"), "grok");
        assert_ne!(launch_base_binary("grok"), "claude");
    }

    #[test]
    fn grok_new_session_id_is_uuid_shaped() {
        let id = grok_new_session_id();
        let re = regex::Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
            .unwrap();
        assert!(re.is_match(&id), "not UUID-shaped: {id}");
        assert!(!id.contains('_'), "ULID slipped through: {id}");
    }

    #[test]
    fn grok_first_start_uses_session_id_and_default_model() {
        let cmd = grok_launch_command(
            "",
            "",
            "",
            "grok-4.6",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        );
        assert_eq!(
            cmd,
            "grok --session-id aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee --model grok-4.6"
        );
    }

    #[test]
    fn grok_create_to_launch_carries_the_model() {
        use crate::api::sessions_legacy::worker_model_env;
        let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        // No model chosen at create: flags stay empty, launch adds grok's default.
        let (flags, _, _) = worker_model_env("grok", "", "", "opus");
        let cmd = grok_launch_command("", &flags, "", &super::default_model_for_provider("grok"), id);
        assert_eq!(cmd, format!("grok --session-id {id} --model grok-4.6"));
        // A chosen model rides in flags and wins over the default.
        let (flags, _, resolved) = worker_model_env("grok", "grok-4.5", "", "opus");
        assert_eq!(resolved, "grok-4.5");
        let cmd = grok_launch_command("", &flags, "", &super::default_model_for_provider("grok"), id);
        assert_eq!(cmd, format!("grok --session-id {id} --model grok-4.5"));
    }

    #[test]
    fn grok_resume_uses_resume_not_session_id() {
        let cmd = grok_launch_command(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "--model grok-4.5",
            "",
            "grok-4.6",
            "should-not-appear",
        );
        assert_eq!(
            cmd,
            "grok --resume aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee --model grok-4.5"
        );
        assert!(!cmd.contains("--session-id"));
        assert!(!cmd.contains("should-not-appear"));
    }
}

#[cfg(test)]
pub(super) mod opencode_provider_tests {
    use super::{
        default_model_for_provider, launch_base_binary, opencode_config_content_with_model,
        opencode_launch_opts, opencode_model_from_flags, provider_yolo_flag, SESSION_PROVIDERS,
    };

    #[test]
    fn opencode_is_a_session_provider_and_launches_opencode() {
        assert!(SESSION_PROVIDERS.contains(&"opencode"));
        assert_eq!(launch_base_binary("opencode"), "opencode");
        assert_ne!(launch_base_binary("opencode"), "claude");
    }

    #[test]
    fn opencode_yolo_is_auto_and_the_structured_default_model_is_pinned() {
        assert_eq!(provider_yolo_flag("opencode"), "--auto");
        // PINNED, not invented: the agent's own default was measured answering
        // `503 Endpoint is unavailable` on every ACP turn (2026-10-25), so the
        // fleet runs one known-good model unless the worker or
        // `AMUX_OPENCODE_MODEL` says otherwise.
        assert_eq!(
            default_model_for_provider("opencode"),
            crate::opencode::DEFAULT_MODEL
        );
        assert_eq!(crate::opencode::DEFAULT_MODEL, "opencode/deepseek-v4.1-flash-free");
    }

    #[test]
    fn opencode_launch_is_standalone_and_drops_model_flags() {
        // `--standalone` is load-bearing: without a private server the TUI
        // reads config from the shared background service, which never saw the
        // worker's OPENCODE_CONFIG_CONTENT (measured live 2026-10-16).
        let opts = opencode_launch_opts("--dangerously-skip-permissions", "");
        assert!(opts.contains("--standalone"), "private server is the scoped-context channel: {opts}");
        assert!(opts.contains("--auto"), "{opts}");
        assert!(
            !opts.contains("--dangerously-skip-permissions"),
            "claude's yolo spelling must not leak: {opts}"
        );

        // NO MODEL, EVER, on this launch path. Measured 2026-10-25 on
        // opencode 2.1.4: the TUI has no --model flag, and one on the command
        // line prints `ERROR Unrecognized flag: --model in command opencode`
        // and the lane never starts (a live worker did exactly that). Model
        // selection belongs to the structured paths (`run --model`, ACP
        // `session/set_config_option`).
        assert!(!opts.contains("--model"), "the TUI rejects --model: {opts}");

        // A worker's flags carrying --model/-m/--model= are stripped, in every
        // spelling, and nothing is invented in their place.
        for flags in [
            "--model opencode-go/deepseek-v4.1-flash",
            "--model=opencode-go/deepseek-v4.1-flash",
            "-m opencode-go/deepseek-v4.1-flash",
        ] {
            let opts = opencode_launch_opts(flags, "");
            assert!(!opts.contains("deepseek-v4.1-flash"), "{flags} -> {opts}");
            assert!(!opts.contains("--model"), "{flags} -> {opts}");
            assert!(!opts.contains("-m "), "{flags} -> {opts}");
            assert_eq!(opts.trim(), "--standalone", "{flags} -> {opts}");
        }

        // extra_flags (the resume choreography) cannot smuggle one back in.
        let opts = opencode_launch_opts("", "--model opencode-go/beam-free --continue");
        assert!(!opts.contains("--model"), "{opts}");
        assert!(!opts.contains("beam-free"), "{opts}");
        assert!(opts.contains("--continue"), "unrelated flags survive: {opts}");

        // A user-supplied --standalone is not duplicated.
        let opts = opencode_launch_opts("--standalone", "");
        assert_eq!(opts.matches("--standalone").count(), 1, "{opts}");

        // Even with nothing configured, the private server rides along.
        let opts = opencode_launch_opts("", "");
        assert_eq!(opts.trim(), "--standalone");
    }

    #[test]
    fn opencode_model_is_extracted_from_either_flag_string_and_both_spellings() {
        assert_eq!(
            opencode_model_from_flags("--model opencode-go/deepseek-v4.1-flash", ""),
            Some("opencode-go/deepseek-v4.1-flash".to_string())
        );
        assert_eq!(
            opencode_model_from_flags("", "--model=opencode-go/mimo-v2.6-flash"),
            Some("opencode-go/mimo-v2.6-flash".to_string())
        );
        assert_eq!(opencode_model_from_flags("--auto", ""), None);
        assert_eq!(opencode_model_from_flags("", ""), None);
        // CC_FLAGS (the created-with model) wins over an extra flag.
        assert_eq!(
            opencode_model_from_flags("--model a/b", "--model c/d"),
            Some("a/b".to_string())
        );
    }

    #[test]
    fn opencode_model_merges_into_inline_config_without_losing_instructions() {
        // No scoped context yet: the object starts out carrying the model.
        let only = opencode_config_content_with_model(None, "opencode-go/mimo-v2.6-flash");
        let value: serde_json::Value = serde_json::from_str(&only).expect("valid json");
        assert_eq!(value["model"], "opencode-go/mimo-v2.6-flash");

        // Scoped context present: BOTH payloads survive. They share one env
        // var, and a second `-e` pair would have silently dropped one of them.
        let existing = r#"{"instructions":["/home/x/.amux/rules/oc.md"]}"#;
        let merged =
            opencode_config_content_with_model(Some(existing), "opencode-go/mimo-v2.6-flash");
        let value: serde_json::Value = serde_json::from_str(&merged).expect("valid json");
        assert_eq!(value["model"], "opencode-go/mimo-v2.6-flash");
        assert_eq!(value["instructions"][0], "/home/x/.amux/rules/oc.md");

        // A corrupt inline value must not take the launch down with it.
        let repaired = opencode_config_content_with_model(Some("not json"), "a/b");
        let value: serde_json::Value = serde_json::from_str(&repaired).expect("valid json");
        assert_eq!(value["model"], "a/b");
    }
}

#[cfg(test)]
pub(super) mod muse_launch_tests {
    use super::{
        launch_base_binary, muse_launch_command, muse_pick_session, provider_yolo_flag,
        SESSION_PROVIDERS,
    };

    #[test]
    fn muse_is_a_session_provider_and_launches_muse() {
        assert!(SESSION_PROVIDERS.contains(&"muse"));
        assert_eq!(launch_base_binary("muse"), "muse");
        assert_ne!(launch_base_binary("muse"), "claude");
    }

    #[test]
    fn muse_first_start_is_bare_with_no_session_id_flag() {
        let cmd = muse_launch_command("", "", "", "muse-spark-1.3-contributor");
        assert_eq!(cmd,
            "MUSE_EXPERIMENTAL_PLUGINS=on muse --model muse-spark-1.3-contributor --approval-mode never --trust-workspace");
        assert!(
            !cmd.contains("--session-id"),
            "muse has no such flag: {cmd}"
        );
        assert!(
            !cmd.contains("resume"),
            "a first start has nothing to resume"
        );
    }

    #[test]
    fn muse_resume_uses_the_stored_uuid_never_last() {
        let cmd = muse_launch_command(
            "01a081b8-006e-7182-98af-dd0820be4f61",
            "--model muse-spark-1.2",
            "",
            "muse-spark-1.3-contributor",
        );
        assert_eq!(
            cmd,
            "MUSE_EXPERIMENTAL_PLUGINS=on muse resume 01a081b8-006e-7182-98af-dd0820be4f61 \
             --model muse-spark-1.2 --approval-mode never --trust-workspace"
                .replace("\\\n             ", " ")
                .as_str()
        );
        assert!(
            !cmd.contains("--last"),
            "--last crosses lanes in a shared CC_DIR"
        );
    }

    #[test]
    fn muse_launch_uses_provider_correct_yolo_and_never_claudes_flag() {
        assert_eq!(provider_yolo_flag("muse"), "--yolo");
        let cmd = muse_launch_command(
            "",
            "--dangerously-skip-permissions --model muse-spark-1.3-contributor",
            "",
            "muse-spark-1.3-contributor",
        );
        assert_eq!(
            cmd,
            "MUSE_EXPERIMENTAL_PLUGINS=on muse --model muse-spark-1.3-contributor --yolo --trust-workspace"
        );
        assert!(!cmd.contains("--dangerously-skip-permissions"), "{cmd}");
    }

    #[test]
    fn muse_automatic_approval_keeps_the_sandbox() {
        let cmd = muse_launch_command("", "", "", "muse-spark-1.3-contributor");
        assert!(cmd.contains("--approval-mode never"), "{cmd}");
        assert!(!cmd.contains("--disable-sandbox"), "{cmd}");
        assert!(!cmd.contains("--yolo"), "{cmd}");
    }

    #[test]
    fn pick_session_takes_the_one_new_session_even_with_no_workspace_recorded() {
        // THE CASE A LIVE LAUNCH ACTUALLY PRODUCES: muse has not written
        // workspace_root yet (it logs `"workspace_roots":[]` at startup). An
        // earlier version keyed on that field and rejected every real start.
        let new = vec![("id-1".to_string(), None)];
        assert_eq!(muse_pick_session(&new, "/repo/obrist/").unwrap(), "id-1");
    }

    #[test]
    fn pick_session_trims_the_trailing_slash_cc_dir_carries() {
        let new = vec![
            ("id-1".to_string(), Some("/repo/obrist".to_string())),
            ("id-2".to_string(), Some("/repo/other".to_string())),
        ];
        assert_eq!(muse_pick_session(&new, "/repo/obrist/").unwrap(), "id-1");
    }

    #[test]
    fn pick_session_ignores_sessions_from_other_workspaces() {
        let new = vec![
            ("id-1".to_string(), Some("/repo/other".to_string())),
            ("id-2".to_string(), Some("/repo/obrist".to_string())),
        ];
        assert_eq!(muse_pick_session(&new, "/repo/obrist").unwrap(), "id-2");
    }

    #[test]
    fn pick_session_refuses_when_several_appear_and_none_is_attributable() {
        let new = vec![("id-1".to_string(), None), ("id-2".to_string(), None)];
        let err = muse_pick_session(&new, "/repo/obrist").unwrap_err();
        assert!(err.contains("refusing to guess"), "{err}");
    }

    #[test]
    fn pick_session_refuses_to_guess_between_two_in_one_workspace() {
        let new = vec![
            ("id-1".to_string(), Some("/repo/obrist".to_string())),
            ("id-2".to_string(), Some("/repo/obrist".to_string())),
        ];
        let err = muse_pick_session(&new, "/repo/obrist").unwrap_err();
        assert!(err.contains("refusing to guess"), "{err}");
    }

    #[test]
    fn muse_intent_scan_finds_an_accepted_prompt_and_ignores_other_records() {
        use super::muse_intent_in_tail;
        // Shape taken from a real muse session.jsonl.
        let accepted = r#"{"payload_type":"runtime.session.user_intent.accepted","payload":{"semantic_kind":{"kind":"chat"},"refill_blocks":[{"kind":"text","text":"Reply with only the word ok"}]}}"#;
        assert!(muse_intent_in_tail(accepted, "Reply with only the word ok"));
        // The same text in a NON-acceptance record is not proof it was submitted.
        let other = r#"{"payload_type":"runtime.session.task","payload":{"text":"Reply with only the word ok"}}"#;
        assert!(!muse_intent_in_tail(other, "Reply with only the word ok"));
        assert!(!muse_intent_in_tail(accepted, "some other message"));
    }

    #[test]
    fn pick_session_reports_when_nothing_matched() {
        assert!(muse_pick_session(&[], "/repo/obrist").is_err());
    }
}

/// The error a CLI left above the shell prompt it exited to.
pub(super) fn exit_error_line(screen: &str) -> String {
    screen.lines().rev().map(str::trim)
        .find(|l| l.to_ascii_lowercase().starts_with("error"))
        .map(|l| l.chars().take(200).collect()).unwrap_or_default()
}

pub(crate) fn provider_label(provider: &str) -> &str {
    match provider {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "iterm2" => "iTerm2",
        "ollama" => "Ollama",
        "grok" => "Grok",
        "muse" => "Muse Code",
        "opencode" => "OpenCode",
        other => {
            if other.is_empty() {
                "Claude Code"
            } else {
                other
            }
        }
    }
}

pub(super) fn get_default_model() -> String {
    let defaults = EnvFile::load(&home().join("defaults.env"));
    let m = extract_model_from_flags(defaults.get_or("CC_DEFAULT_FLAGS", ""));
    if m.is_empty() {
        "sonnet".into()
    } else {
        m
    }
}

// ---------------------------------------------------------------------------
// Shared-DB helpers. All writes ride the store's writer thread; every table
// is CREATEd IF NOT EXISTS first so a fresh Rust-only AMUX_HOME (unit tests)
// works — on the live shared DB these are no-ops against Python's schema.
// ---------------------------------------------------------------------------

pub(crate) fn ensure_fleet_tables(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    // It may live in the attached history database (db::table_resolves).
    if !crate::db::table_resolves(conn, "session_events") {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT, ts REAL NOT NULL,
                session TEXT NOT NULL DEFAULT '', type TEXT NOT NULL,
                data TEXT, idem TEXT, source TEXT NOT NULL DEFAULT '');
             CREATE UNIQUE INDEX IF NOT EXISTS idx_sev_idem ON session_events(idem) WHERE idem IS NOT NULL;",
        )?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS steering_queue (
            id TEXT PRIMARY KEY, session TEXT NOT NULL, text TEXT NOT NULL,
            queued_at REAL NOT NULL, guard TEXT);
         CREATE TABLE IF NOT EXISTS steering_history (
            id TEXT PRIMARY KEY, session TEXT NOT NULL, text TEXT NOT NULL,
            queued_at REAL, delivered_at REAL NOT NULL);
         CREATE TABLE IF NOT EXISTS share_tokens (
            token TEXT PRIMARY KEY, session TEXT NOT NULL,
            perms TEXT NOT NULL DEFAULT 'output', created_at INTEGER NOT NULL,
            expires_at INTEGER, label TEXT NOT NULL DEFAULT '');
         CREATE TABLE IF NOT EXISTS send_dedup (
            session TEXT NOT NULL, msg_id TEXT NOT NULL, ts INTEGER NOT NULL,
            PRIMARY KEY (session, msg_id));
         CREATE TABLE IF NOT EXISTS cmd_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL,
            type TEXT NOT NULL DEFAULT 'direct', session TEXT NOT NULL DEFAULT '',
            ts INTEGER NOT NULL, origin TEXT NOT NULL DEFAULT '');
         CREATE TABLE IF NOT EXISTS prefs (key TEXT PRIMARY KEY, value TEXT);",
    )?;
    // A reservation is not acceptance. Older rows have no receipt and remain
    // uncertain rather than being upgraded into a fabricated delivery receipt.
    let _ = conn.execute("ALTER TABLE send_dedup ADD COLUMN receipt_id TEXT", []);
    // What a reservation is for, so a stranded check can refuse a text that was
    // not the one reserved (AMUX-4594).
    let _ = conn.execute("ALTER TABLE send_dedup ADD COLUMN text_sha TEXT", []);
    // Python's steering_queue predates `guard` and gained it via ALTER; a DB
    // created by Python's schema block lacks it. Add-if-missing, ignore
    // "duplicate column".
    let _ = conn.execute("ALTER TABLE steering_queue ADD COLUMN guard TEXT", []);
    // WHO SENT IT (AMUX-2785). A stalled queue's one actionable notification is
    // to the SENDER — they hold the false belief ("I sent it") and they are the
    // only party who can act — and until now the row did not record who that
    // was, so the stall warning had nobody to tell and went to a log instead.
    let _ = conn.execute(
        "ALTER TABLE steering_queue ADD COLUMN sender TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE steering_queue ADD COLUMN delay_after_idle_s INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // Scheduled delivery (epoch seconds; 0 = none). See STEER_DUE_AT_SQL.
    let _ = conn.execute(
        "ALTER TABLE steering_queue ADD COLUMN deliver_at REAL NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE cmd_history ADD COLUMN origin TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute("ALTER TABLE cmd_history ADD COLUMN queue_id TEXT", []);
    // Migration 0088 carries the same ADDCOL for migrated DBs (F8(e)).
    let _ = conn.execute("ALTER TABLE cmd_history ADD COLUMN repeat_of INTEGER", []);
    // The trace a delivery ran under (governance PR 8, api/trace.rs): metadata
    // only, never text in the message (A2, A9).
    for col in ["trace_id", "span_id", "parent_span_id", "trace_source"] {
        let _ = conn.execute(&format!("ALTER TABLE cmd_history ADD COLUMN {col} TEXT"), []);
    }
    // Where the instruction came from (governance PR 14,
    // api/instruction_provenance.rs): derived from the proven sender, never
    // from the message text. Metadata, so an isolated worker gets it too.
    for col in ["source_kind", "source_ref", "relayed_from"] {
        let _ = conn.execute(&format!("ALTER TABLE cmd_history ADD COLUMN {col} TEXT"), []);
    }
    // The provenance columns first exist here. At a schedule boundary many
    // checks can share a worker with thousands of peer messages and only
    // eight owner receipts. Walk those receipts in issue order without
    // loading each unrelated message. A missing index only costs time.
    if let Err(error) = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_cmd_history_owner_session_ts
         ON cmd_history(session,ts) WHERE type='user' AND source_kind='owner'",
        [],
    ) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(%error, measured=false, n_considered=0,
                verdict="owner_receipt_index_unavailable", "using the existing message index");
        });
    }
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_cmd_history_trace ON cmd_history(trace_id) WHERE trace_id IS NOT NULL",
        [],
    );
    // Dead-lettered vs delivered must be distinguishable in history
    // (AMUX-3110; migration 0024 carries the same ADDCOL for migrated DBs,
    // this covers a DB bootstrapped through this legacy path).
    let _ = conn.execute("ALTER TABLE steering_history ADD COLUMN outcome TEXT", []);
    // WHICH JOB PRODUCED IT (AMUX-3562). steering_queue has carried guard/sender
    // for a while and history dropped both at delivery — i.e. discarded the
    // producer at exactly the moment the row became the evidence. Migration 0029
    // carries the same ADDCOLs for migrated DBs; this covers a DB bootstrapped
    // through this legacy path.
    let _ = conn.execute("ALTER TABLE steering_history ADD COLUMN guard TEXT", []);
    let _ = conn.execute("ALTER TABLE steering_history ADD COLUMN sender TEXT", []);
    Ok(())
}
pub(super) fn now_i64() -> i64 {
    now_f64() as i64
}

/// py:7593 _emit_event — append-only, idempotent on `idem`, never fails the
/// caller.
pub(crate) async fn emit_event(
    state: &AppState,
    session: &str,
    etype: &str,
    data: Option<Value>,
    idem: Option<String>,
    source: &str,
) {
    // Subscriptions read the ledger itself (runtime_jobs::event_dispatch), so
    // every writer of session_events reaches them, not only this function.
    emit_event_store(&state.store, session, etype, data, idem, source).await;
}

/// [`emit_event`] addressed by store — see [`steer_enqueue_store`] for why
/// both variants exist rather than a second copy of the write.
pub(crate) async fn emit_event_store(
    store: &crate::db::SharedStore,
    session: &str,
    etype: &str,
    data: Option<Value>,
    idem: Option<String>,
    source: &str,
) {
    let session = session.to_string();
    let etype = etype.to_string();
    let source = source.to_string();
    // SCRUB AT INTAKE (gs12 review, finding 9). Every event written through
    // here, `chat.message` included, carries copied text; a credential the
    // owner pasted into a Chat tab was stored verbatim and so reached the
    // restic backup of ~/.amux. The delivered message is untouched: only the
    // stored copy is masked, and the row says how many values were.
    let data = data.map(|mut d| {
        let n = redact_json_secrets(&mut d);
        if n > 0 {
            if let Some(o) = d.as_object_mut() {
                o.insert("secrets_redacted".into(), json!(n));
            }
            tracing::warn!(session = %session, etype = %etype, redacted = n, measured = true, n_considered = 1,
                verdict = "secret_redacted_at_intake",
                "credential-shaped value(s) masked before this event was stored; keep secrets in the vault");
        }
        d
    });
    let _ = store
        .write_async(move |conn| {
            ensure_fleet_tables(conn)?;
            conn.execute(
                "INSERT OR IGNORE INTO session_events (ts, session, type, data, idem, source) VALUES (?,?,?,?,?,?)",
                rusqlite::params![
                    now_f64(),
                    session,
                    etype,
                    data.map(|d| d.to_string()),
                    idem,
                    source
                ],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: lifecycle_change(&session, &etype) })
        })
        .await;
}

/// THE OPEN PAGE HEARS A START OR STOP (owner, 2026-12-22: "the status of the
/// worker is not updating"). A lifecycle event wrote only its ledger row, so a
/// stop or start reached an open dashboard only when some other worker's change
/// made it refetch the list. On a quiet fleet an idle stop never showed, and a
/// restarted worker kept its "stopped" badge until its first turn report. Each
/// lifecycle event now publishes a Session change, so the client refetches.
/// The runtime cache is dropped first, inside the writer, so that refetch sees
/// the new process state (the same order as `report_post`).
pub(super) fn lifecycle_change(session: &str, etype: &str) -> Vec<crate::db::PendingEvent> {
    if !matches!(etype, "session.started" | "session.stopped" | "session.start_failed" | "session.woken") {
        return vec![];
    }
    crate::api::sessions_legacy::invalidate_sessions_runtime_cache();
    vec![crate::db::PendingEvent {
        entity_type: amux_core::revision::EntityType::Session,
        entity_id: session.to_string(),
        mutation: amux_core::revision::MutationKind::Updated,
        payload: Some(json!({"lifecycle": etype})),
    }]
}

/// Persist the refusal when transport intent tries to make substantive work
/// cardless.
///
/// This lives at the message classification/write boundary, not in the
/// sessions projection. The old read-path warning needed an unbounded
/// process-global set keyed by every historical `(session, ts)` merely to keep
/// each `/api/sessions` refresh from logging the same row again. That set grew
/// forever and forgot everything on restart. The session event's unique `idem`
/// is the receipt now: only the write which inserts it emits the WARN, and the
/// evidence survives process generations.
pub(super) async fn record_rejected_cardless_receipt(state: &AppState, session: &str, message_row_id: i64) {
    if message_row_id <= 0 {
        tracing::warn!(
            target: "amux::sessions",
            %session,
            measured = false,
            n_considered = 0,
            verdict = "cardless_rejection_receipt_missing_message",
            "substantive no-board prompt could not persist its cardless-refusal receipt because its message row was unavailable"
        );
        return;
    }
    let session = session.to_string();
    let session_for_write = session.clone();
    let idem = format!("cardless-rejected:message:{message_row_id}");
    let result = state
        .store
        .write_async(move |conn| {
            ensure_fleet_tables(conn)?;
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO session_events (ts, session, type, data, idem, source) \
                 VALUES (?1,?2,'task.cardless_rejected',?3,?4,'prompt-capture')",
                rusqlite::params![
                    now_f64(),
                    session_for_write,
                    json!({
                        "message_id": format!("MSG-{message_row_id}"),
                        "reason": "transport-intent-is-not-semantic-exemption",
                        "requested_no_board": true,
                        "measured": true,
                        "n_considered": 1,
                        "verdict": "substantive_cardless_marker_rejected",
                    })
                    .to_string(),
                    idem,
                ],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: inserted > 0,
                events: vec![],
            })
        })
        .await;
    match result {
        Ok(reply) if reply.applied => tracing::warn!(
            target: "amux::sessions",
            %session,
            message_id = %format!("MSG-{message_row_id}"),
            measured = true,
            n_considered = 1,
            verdict = "substantive_cardless_marker_rejected",
            "runtime/board truth rejected transport-only cardless intent and persisted the audit receipt"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(
            target: "amux::sessions",
            %session,
            message_id = %format!("MSG-{message_row_id}"),
            %error,
            measured = false,
            n_considered = 1,
            verdict = "cardless_rejection_receipt_write_failed",
            "runtime/board truth rejected transport-only cardless intent but could not persist the audit receipt"
        ),
    }
}

/// The secret-redaction pass Python applies before any chat text lands in a
/// DB row (py:8676 _cmd_hist_record / py:8655 steer history — AMUX-2525).
/// Same pattern family as the delivery/history redactor (py:21478). Terminal
/// output itself is intentionally preserved; this helper protects copied text
/// that is about to enter a shared record.
pub(crate) fn redact_secrets(text: &str) -> String {
    redact_secrets_counted(text).0
}

/// [`redact_secrets`] plus how many values it masked.
///
/// The env-name and known-prefix families below missed both credentials the
/// owner pasted into a Chat tab in the gs12 review (MSG-89154, MSG-91073):
/// a Postgres DSN with its password in the URL plus a base64 password labelled
/// `pw`, and a turbopuffer key labelled `turbopuffer api key:`. Both reached
/// `cmd_history.text` and `session_events` verbatim. The INTAKE families add:
/// a password in URL userinfo, a lowercase or spaced label (`api key:`,
/// `password =`, `pw:`), and the `tpuf_`, `glpat-`, `xox?-`, `AKIA`, Stripe
/// and JWT prefixes.
pub(crate) fn redact_secrets_counted(text: &str) -> (String, usize) {
    let (out, n) = redact_secrets_base(text);
    let (out, m) = redact_intake_shapes(&out);
    (out, n + m)
}

pub(super) fn redact_intake_shapes(text: &str) -> (String, usize) {
    let mut hits = 0usize;
    // scheme://user:PASSWORD@host keeps the scheme, user and host.
    let url = cached_re!(r"(?i)\b([a-z][a-z0-9+.-]*://[^\s:/@]+:)([^\s@/]{3,})@");
    let out = url.replace_all(text, |c: &regex::Captures| {
        if &c[2] == "REDACTED" {
            return c[0].to_string();
        }
        hits += 1;
        format!("{}REDACTED@", &c[1])
    });
    // A label a person types, then the value. The label may be spaced or
    // lowercase; the value must look like a token (6+ non-space chars) so
    // "the password is in the vault" stays readable.
    let label = cached_re!(
        r"(?i)\b((?:api[ _-]?key|access[ _-]?key|secret[ _-]?key|private[ _-]?key|client[ _-]?secret|password|passwd|passphrase|pwd|pw|secret|token|bearer)(?:\s*(?::=|[:=]|\bis\b)\s*|\s+))([^\s,;]{6,})"
    );
    let out = label.replace_all(&out, |c: &regex::Captures| {
        let v = &c[2];
        // Prose after a label ("token budget", "password reset", a secret's
        // NAME such as `turbopuffer-api-key`) is prose and stays readable:
        // the value needs a digit, base64 punctuation, or 16+ mixed-case chars.
        let b = v.as_bytes();
        let tokenish = b.iter().any(|x| x.is_ascii_digit() || matches!(x, b'+' | b'/' | b'='))
            || (b.len() >= 16 && b.iter().any(u8::is_ascii_uppercase) && b.iter().any(u8::is_ascii_lowercase));
        // A path (`pwd /tmp/x`, `token: ./out/file`) is not a credential.
        let path = v.starts_with(['/', '~', '.', '$']);
        if !tokenish || path || v.contains("REDACTED") {
            return c[0].to_string();
        }
        hits += 1;
        format!("{}REDACTED", &c[1])
    });
    let pref = cached_re!(
        r"\b(?:tpuf_[A-Za-z0-9]{16,}|glpat-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|A[KS]IA[0-9A-Z]{16}|[sr]k_(?:live|test)_[A-Za-z0-9]{16,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})"
    );
    let out = pref.replace_all(&out, |_: &regex::Captures| {
        hits += 1;
        "SECRET_REDACTED".to_string()
    });
    let pem = cached_re!(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----");
    let out = pem.replace_all(&out, |_: &regex::Captures| {
        hits += 1;
        "SECRET_REDACTED".to_string()
    });
    (out.into_owned(), hits)
}

/// Every string inside a JSON payload through [`redact_secrets_counted`].
pub(crate) fn redact_json_secrets(v: &mut Value) -> usize {
    match v {
        Value::String(s) => {
            let (out, n) = redact_secrets_counted(s);
            if n > 0 {
                *s = out;
            }
            n
        }
        Value::Array(a) => a.iter_mut().map(redact_json_secrets).sum(),
        Value::Object(o) => o.values_mut().map(redact_json_secrets).sum(),
        _ => 0,
    }
}

pub(super) fn redact_secrets_base(text: &str) -> (String, usize) {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"((?:mxp|usr|ret)_sk)_[A-Za-z0-9_-]+|((?i:[A-Z_][A-Z0-9_]*(?:PASSWORD|PASSWD|PWD|SECRET|TOKEN|API_KEY|ACCESS_KEY|PRIVATE_KEY|CLIENT_SECRET|CREDENTIAL|_KEY)[A-Z0-9_]*=))[^\s\r\n]+|(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]+|sk-ant-[A-Za-z0-9_-]+|sk-proj-[A-Za-z0-9_-]+|sk[_-][A-Za-z0-9]{32,}|AIza[0-9A-Za-z_-]{30,}|(?:phx|phc)_[A-Za-z0-9]+",
        )
        .expect("redact regex")
    });
    let mut hits = 0usize;
    let out = re
        .replace_all(text, |caps: &regex::Captures| {
            let masked = if let Some(p) = caps.get(1) {
                format!("{}_REDACTED", p.as_str())
            } else if let Some(p) = caps.get(2) {
                format!("{}REDACTED", p.as_str())
            } else {
                "SECRET_REDACTED".to_string()
            };
            // Re-redacting an already-masked value is not a new hit.
            if masked != caps[0] {
                hits += 1;
            }
            masked
        })
        .into_owned();
    (out, hits)
}

// NO PER-SESSION ROW CAP on the Messages ledger (gs12 review, 2026-10-18).
// The recorder used to keep only the newest 200 rows per session and delete
// the rest on every insert. mxp-gs12 took 200 messages in four days, so its
// Messages tab began on day five and the owner's first four days of direction
// (the /goal handoff, "approve all", the DSAR condition) were gone from the one
// place the owner reads history. CLAUDE.md requires isolation to preserve
// owner input and message history, and a busy worker lost it fastest. The age
// sweep in `runtime_jobs::storage` (`AMUX_CMD_HISTORY_RETAIN_DAYS`, 90 days)
// is the bound, the same for every session, and `GET /api/history?counts=1`
// publishes where a session's history now begins and why.

/// How a message actually reached the worker (migration 0014).
///
/// A DELIVERY FACT, not an inference from `type`. The distinction earns its
/// place because of the raw-tmux incident: when `POST /api/workers/<n>/send`
/// 405'd, the CLI injected keystrokes with no origin stamp, no audit row and
/// unverified arrival — and those messages recorded byte-identically to a clean
/// direct send, because `type` has no cell for "delivered by a degraded path".
///
/// `None` is a real answer: rows written before 0014, and any path that has not
/// been taught to declare itself, stay NULL. Never defaulted to `Direct` —
/// asserting a delivery path we did not observe is exactly the
/// unknown-rendered-as-healthy bug.
#[derive(Debug, Clone, Copy, PartialEq)]
// NOTE — there is deliberately no `Fallback` variant. The raw-tmux degradation
// happens in the CLI, client-side, precisely WHEN THE SERVER IS UNREACHABLE, so
// this recorder is structurally blind to it: if the server could record it,
// there would have been no fallback. A variant nothing can construct is a
// vocabulary entry pretending to be an observation (and clippy's
// never-constructed warning is right to refuse it). Recording that path needs
// the CLI to report it retroactively on reconnect — AMUX-2670.
pub(crate) enum Delivery {
    /// Handed to a live session at the moment of the request.
    Direct,
    /// Parked on the steering queue, delivered at a later turn boundary.
    Queued,
    /// Accepted by the board controller; the raw command is not a pane send.
    Board,
    /// Typed straight into the worker's pane by a person, bypassing amux's
    /// send path. Observed afterwards from the provider's UserPromptSubmit
    /// hook, so amux never delivered it (F8(c), AMUX-5241).
    Pane,
}

impl Delivery {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Delivery::Direct => "direct",
            Delivery::Queued => "queued",
            Delivery::Board => "board",
            Delivery::Pane => "pane",
        }
    }
}

// `cmd_hist_record` (py:8676 _cmd_hist_record) IS DELETED, not merely unused
// (AF-159). It was a one-line wrapper hardcoding `DeliveryMeta::direct()`, and
// its single caller was the STEER branch — so the only thing it ever did in
// production was record a message that had just been enqueued as though it had
// been delivered straight to the lane. Fixing that caller left the wrapper
// with no users and every future caller the same trap, ready to be reached for
// by name because it is the short one. The recorder that survives
// (`cmd_hist_record_full`) makes you state the delivery kind, which is the
// point: there is no longer a spelling of "record this" that quietly asserts
// direct delivery.

/// A scheduled command that was DELIVERED (origin includes the exact schedule
/// id, so the row is clickable and can be joined back to its run). Only
/// called once delivery is confirmed — recording history for a command that
/// never landed is how the Messages tab starts disagreeing with the run log.
pub(crate) async fn cmd_hist_record_schedule(
    state: &AppState,
    session: &str,
    text: &str,
    origin: &str,
) {
    cmd_hist_record_full(
        state,
        session,
        text,
        "schedule",
        origin,
        false,
        DeliveryMeta::direct(),
    )
    .await
}

/// The full recorder. `queued_at` is the moment the message entered the
/// steering queue (`None` for anything not queued), so the wait a message
/// endured is answerable from the row the Messages tab already reads instead of
/// requiring a join against `steering_history` that nothing performs.
/// Ceiling on the sender-context blob (AMUX-4693). Generous for the documented
/// keys (device, platform, app version, timezone, local time, coordinates) and
/// far below anything that could bloat the Messages ledger a lane reads on
/// every refresh.
pub(super) const CLIENT_META_MAX_BYTES: usize = 2048;

/// What is known about a message beyond its text.
///
/// The first three are one fact: HOW it reached a lane and whether it was ever
/// seen to submit. They are written together, read together, and are
/// meaningless apart — `queued_at` without `delivery` cannot say what it timed.
///
/// `client_meta` is NOT that fact and is not pretended to be. It is the context
/// the sender composed in, true at compose time rather than at delivery time,
/// and independent of all three. It rides here because this struct is what the
/// recorder already threads, and an eighth parameter would trip the
/// argument-count lint this struct was introduced to satisfy — a practical
/// reason, stated as one, rather than a claim that the fields belong together.
#[derive(Default, Clone, Copy)]
pub(crate) struct DeliveryMeta<'a> {
    pub delivery: Option<Delivery>,
    pub queued_at_ms: Option<i64>,
    /// The sender's own context as a JSON object string (AMUX-4693): device,
    /// platform, app version, timezone, local clock time, and coordinates when
    /// that device granted permission.
    ///
    /// `None` means THIS CLIENT TOLD US NOTHING, and must never be rendered as
    /// an absent location or a zero fix. Every row written before 0074, and
    /// every caller that is not a human send, is None forever.
    pub client_meta: Option<&'a str>,
    /// AMUX-2643. None means "not verified", NEVER "failed" — the queued path
    /// has submitted nothing yet. Inventing one here would be the mislabelling
    /// 0014 exists to end.
    ///
    /// This used to end "and the deliverer stamps a verdict when it lands".
    /// NOTHING DOES (AMUX-3541): `UPDATE cmd_history` appears twice in this
    /// crate and both set `card_id`. The claim was made in four places and
    /// implemented in none, so a queued row's verdict stays None forever. The
    /// promise is removed rather than softened, because a docstring that
    /// describes an unbuilt mechanism is what got `delivered_at` believed.
    pub submit_verdict: Option<&'a str>,
    /// The earlier owner message this one repeats (F8(e), migration 0088).
    /// None for everything that is not a detected repeat.
    pub repeat_of: Option<i64>,
}

impl DeliveryMeta<'_> {
    pub(crate) fn board(at_ms: i64) -> Self {
        Self {
            delivery: Some(Delivery::Board),
            queued_at_ms: Some(at_ms),
            submit_verdict: Some("accepted"),
            client_meta: None,
            repeat_of: None,
        }
    }
    /// A send handed straight to a live lane, with nothing to verify.
    pub(crate) fn direct() -> Self {
        DeliveryMeta {
            delivery: Some(Delivery::Direct),
            ..Default::default()
        }
    }

    /// A message put on the STEERING QUEUE, which has submitted nothing yet
    /// (AF-159). `queued_at` is when the wait started; `submit_verdict` stays
    /// None because that is the documented, correct value for a message that
    /// has not been submitted — the whole point of the column.
    ///
    /// This exists because the steer branch used `direct()` for a message it
    /// had just handed to `steer_enqueue`, so a third of `type='user'` traffic
    /// was recorded as delivery='direct' with a blank verdict. Measured
    /// 2026-08-23 over 7 days: 313 confirmed, 144 blank, 18 retried — and the
    /// 144 were not a hole in the direct path, they were STEERING wearing the
    /// wrong label. The card that found them concluded "none are steering or
    /// queued: every one is delivery='direct'", which the label made true and
    /// the code made false.
    ///
    /// That is why the mislabelling matters more than the blank: blank is
    /// CORRECT for a queued message and WRONG for a direct one, so one label
    /// made the same value mean two things and neither could be read.
    pub(crate) fn queued(at_ms: i64) -> Self {
        DeliveryMeta {
            delivery: Some(Delivery::Queued),
            queued_at_ms: Some(at_ms),
            submit_verdict: None,
            client_meta: None,
            repeat_of: None,
        }
    }
}

/// How recently an identical message must have been recorded for the second
/// one to count as a duplicate DELIVERY rather than a person repeating
/// themselves. Two minutes: long enough to span a retry, a restart and a queue
/// drain; short enough that "run the same command again" is not flagged.
pub(super) const DUP_DELIVERY_WINDOW_MS: i64 = 120_000;

/// Mint a ledger card for a HUMAN prompt delivered via the send path and return
/// its row, or None when the prompt is steering/control (`title_from_prompt`
/// None: `[no-board]`, control words, bare slash commands, <12 chars) or an
/// identical prompt was just retried.
///
/// WHY THIS EXISTS (AMUX-3071): the Python server's `_autotask_from_command`
/// carded every human command and stamped `cmd_history.card_id`. That path was
/// NOT ported to the Rust send/steer flow at the 792ce1f cutover (2026-08-09) —
/// only the orchestrator's DeliverMessage path got
/// `capture_prompt_card`, which the tmux fleet's send path never touches. Result:
/// 330 human prompts from 2026-08-09 onward were recorded with `card_id=NULL` and
/// left no board trace at all — the "no silent work" ledger discipline silently
/// stopped working. This restores it for the send path, mirroring
/// `capture_prompt_card`'s logic (title-from-prompt, open-card dedup, `doing`
/// mint, `capture: session prompt` log marker, `notified=1`). Runs inside the
/// caller's write transaction so the card and the `cmd_history.card_id` link are
/// atomic; the self-description STEER nudge stays orchestrator-only (it needs an
/// async enqueue), but the durable `needs-self-description` TAG is set here so a
/// needy card is still findable.
/// Redact secret-shaped substrings before a prompt is written to the FLEET-
/// READABLE board (AMUX-3384: a NetSuite login password a user typed was
/// auto-captured verbatim into a shared card title+desc; any session GETs
/// /api/board/<id>). Deliberately over-eager — masking a rare long identifier is
/// fine, a credential transiting shared state is not. It kills the LABELLED
/// (`password: …`, `secret=…`), the KNOWN-PREFIX (sk-/ghp_/AKIA/JWT…), the PEM
/// and the long HIGH-ENTROPY shapes. It CANNOT catch a bare, unlabelled,
/// low-entropy password — the inherent limit of pattern redaction — so it is a
/// mitigation, not a guarantee. Applied at BOTH capture sites (this one and the
/// orchestrator's capture_prompt_card) via the body they both derive title+desc
/// from.
pub(crate) fn redact_prompt_secrets(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let mut out = s.to_string();
    // 1. Labelled secrets: keep the label + separator, mask the value. The label
    //    match allows an env-var-style prefix/suffix (AWS_SECRET_ACCESS_KEY=…),
    //    where `\b` fails because `_` is a word char. Separators: `= : := is was`.
    let kv = cached_re!(
        r"(?i)([A-Za-z0-9]*(?:password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key|secret[_-]?key|private[_-]?key|client[_-]?secret|credential)[A-Za-z0-9_]*)([ \t]*(?:[:=]|:=|is|was)[ \t]*)(\S{3,})"
    );
    out = kv.replace_all(&out, "${1}${2}[REDACTED]").to_string();
    // 1b. `Authorization: Bearer <token>` / bare `Bearer <token>`.
    let bearer = cached_re!(r"(?i)\bbearer[ \t]+([A-Za-z0-9._~+/\-]{8,}=*)");
    out = bearer.replace_all(&out, "Bearer [REDACTED]").to_string();
    // 2. Known token prefixes (stripe / github / aws / slack / google / openai / JWT).
    let pref = cached_re!(
        r"(?i)\b(sk-[A-Za-z0-9]{20,}|sk_(?:live|test)_[A-Za-z0-9]{16,}|pk_(?:live|test)_[A-Za-z0-9]{16,}|rk_(?:live|test)_[A-Za-z0-9]{16,}|ghp_[A-Za-z0-9]{20,}|gh[opsu]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|A[KS]IA[0-9A-Z]{12,}|AIza[0-9A-Za-z_\-]{30,}|ya29\.[A-Za-z0-9_\-]{20,}|eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]+)\b"
    );
    out = pref.replace_all(&out, "[REDACTED]").to_string();
    // 3. PEM private-key blocks.
    let pem = cached_re!(
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----"
    );
    out = pem.replace_all(&out, "[REDACTED PRIVATE KEY]").to_string();
    // 4. Long high-entropy runs (>=44 chars, past a 40-hex git sha) that MIX case
    //    or carry base64 punctuation — real keys, not prose or a plain hash.
    let tok = cached_re!(r"[A-Za-z0-9+/_-]{44,}={0,2}");
    out = tok
        .replace_all(&out, |c: &regex::Captures| {
            let m = &c[0];
            // Absolute/relative filesystem paths and lowercase kebab-case
            // filenames are not credentials. The previous "any punctuation"
            // rule treated `/Users/.../video-moderation-launch-9x16` as a
            // token, replacing the useful part of every produced-asset link
            // with `[REDACTED]`. Known token prefixes were already handled
            // above; a path must retain its identity to remain auditable.
            if m.starts_with('/') || m.starts_with("./") || m.starts_with("../") {
                return m.to_string();
            }
            let has_upper = m.bytes().any(|b| b.is_ascii_uppercase());
            let has_lower = m.bytes().any(|b| b.is_ascii_lowercase());
            let has_b64_punct = m.bytes().any(|b| matches!(b, b'+' | b'/' | b'='));
            if (has_upper && has_lower) || has_b64_punct {
                "[REDACTED]".to_string()
            } else {
                m.to_string() // pure-hex / single-case run (git sha, hex hash): leave it
            }
        })
        .to_string();
    out
}

/// Cap on how much of a captured prompt goes into a card's `desc`. Raised from
/// the original 300 (AF-716: 8 captured cards were found silently cut off
/// mid-sentence at exactly 312 chars — "**Prompt:** " is 12 chars — with no
/// marker and no way to tell a short message from a truncated one).
pub(super) const CAPTURE_DESC_CHAR_CAP: usize = 2000;

/// Builds the `**Prompt:** ...` desc every capture card carries. Shared by the
/// mint path and its dedup-lookup path (below) so a truncated desc still finds
/// its own open survivor — the two used to hardcode the same `.take(300)`
/// separately, which is exactly the shape that lets one change and not the
/// other (AF-716).
pub(crate) fn format_captured_desc(body: &str) -> String {
    let total_chars = body.chars().count();
    let desc_body: String = body.chars().take(CAPTURE_DESC_CHAR_CAP).collect();
    if total_chars > CAPTURE_DESC_CHAR_CAP {
        format!(
            "**Prompt:** {desc_body}... [truncated, {CAPTURE_DESC_CHAR_CAP} of {total_chars} chars]"
        )
    } else {
        format!("**Prompt:** {desc_body}")
    }
}

pub(crate) fn mint_capture_card(
    conn: &rusqlite::Connection,
    session_name: &str,
    body: &str,
    now_ms: i64,
    from_peer: bool,
) -> rusqlite::Result<Option<crate::db::board_store::IssueRow>> {
    // Redact secret shapes BEFORE anything derives a title/desc from the prompt —
    // both come from `body`, and the board is fleet-readable (AMUX-3384).
    let redacted = redact_prompt_secrets(body);
    if redacted != body {
        // Surface that the control FIRED (two-fixes rule) without logging the
        // value — so a sweep can confirm redaction is active and see how often a
        // secret is typed. grep "ledger: redacted secret".
        tracing::info!(
            session = %session_name,
            "ledger: redacted secret-shaped content from a captured prompt before carding (AMUX-3384)"
        );
    }
    let body = redacted.as_str();
    let Some(title) = amux_core::board::title_from_prompt(body) else {
        return Ok(None); // steering / control text — mint nothing
    };
    if !session_name.trim().is_empty() && !super::super::board_lifecycle::enabled(session_name) {
        tracing::info!(session = %session_name, measured = true, n_considered = 1,
            verdict = "board_capture_off", "ledger: decompose onto board is off; no capture card minted");
        return Ok(None);
    }
    if session_name.trim().is_empty() {
        return Ok(None);
    }
    if amux_core::board::is_conversational_ack(body) {
        tracing::info!(
            session = %session_name,
            "ledger: conversational ack not carded (recorded in cmd_history only)"
        );
        return Ok(None);
    }
    // A pure status / info query ("status on MSG-29602?", "any update on X?") is
    // answered inline and produces no deliverable, so it is NOT a board work card:
    // the old capture minted it type=code/doing, which a question can never take
    // through the `code` gate (ethos rule 3) and which held the WIP slot until a
    // manual discard (three times in one session — AMUX-3330). It stays in
    // cmd_history (the Messages ledger keeps every prompt); it just does not become
    // a work card, exactly like the steering/control prompts title_from_prompt
    // already declines. Surface it (two-fixes rule): grep
    // "ledger: status-query not carded" to audit the detector, so a wrong
    // suppression of a REAL task is findable in the logs rather than silent.
    if amux_core::board::is_informational_query(body) {
        tracing::info!(
            session = %session_name,
            "ledger: informational prompt not carded (recorded in cmd_history only) — AMUX-3330"
        );
        return Ok(None);
    }
    // A status report, a detailed ack, or a broadcast announcement is peer
    // coordination chatter, not a deliverable this worker owns. Carding it put
    // acks/CI-status/announcements on every recipient's board (2,691 capture
    // cards discarded fleet-wide; one broadcast on 55 boards — AMUX-4498). It
    // stays in cmd_history; it just does not become a work card. Surface it
    // (two-fixes rule): grep "ledger: status report not carded" to audit the
    // detector, so a wrongly suppressed REAL task is findable in the logs.
    if amux_core::board::is_status_report(body) {
        tracing::info!(
            session = %session_name,
            "ledger: status report not carded (recorded in cmd_history only) — AMUX-4498"
        );
        return Ok(None);
    }
    // Provenance gate: a PEER message (from another worker) mints a work card
    // only when it carries a genuine ask. Workers narrate status to each other
    // constantly ("LANDED <sha>", "verified on origin", "read and recorded",
    // "all three landed") and each was carding a `code` task on the recipient's
    // board (owner, 2026-09-14: "workers are populating their board with bogus
    // ... be better about amux task creation"; 82% of 200 recent peer capture
    // cards carried no ask). Human/schedule prompts never reach here with
    // from_peer=true, so the owner's own instructions are unaffected, and a peer
    // message naming a card the recipient already owns was already linked by the
    // reuse path above this call. Surface it (two-fixes rule): grep
    // "ledger: peer message without an ask not carded".
    if from_peer && !amux_core::board::peer_message_wants_action(body) {
        tracing::info!(
            session = %session_name,
            "ledger: peer message without an ask not carded (recorded in cmd_history only) — AMUX-4498"
        );
        return Ok(None);
    }
    // AMUX-3147: the old dedup skipped capturing ANY new task whenever the session
    // held ANY open agent card — so only the FIRST task of a work-session reached
    // the board and every later prompt was silent ("none of these have board
    // items"). It applied a STEERING-path guard to genuine new user tasks: this
    // path is reached only for task-bearing deliveries, and a human, schedule,
    // or peer command IS a new task. Manual work cards also counted, so
    // being mid-work on ANY card blanked the ledger entirely.
    //
    // Narrowed to the guard's real purpose: don't double-card an IDENTICAL retry.
    // The former time-only test swallowed every distinct command sent within 45s,
    // preventing the model from ever seeing or decomposing that work. Equality is
    // checked against the exact captured description; a distinct follow-up cards
    // immediately, and a manual work card never blocks a capture. The first
    // capture claims Doing; follow-ups use triggered Backlog until the worker
    // explicitly switches. Neither state redispatches already-delivered work
    // (AMUX-2613); capture and execution attribution remain separate.
    let window_s: i64 = crate::environment::process("AMUX_CAPTURE_DEDUP_WINDOW_S")
        .and_then(|v| v.parse().ok())
        .unwrap_or(45);
    let cutoff = (now_ms / 1000) - window_s;
    let captured_desc = format_captured_desc(body);
    let recent_capture: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cmd_history WHERE session=?1 AND type='user' \
         AND text=?2 AND card_id IS NOT NULL AND ts>?3",
        rusqlite::params![session_name, body, cutoff * 1000],
        |r| r.get(0),
    )?;
    if recent_capture > 0 {
        // Surface the skip (two-fixes rule): a dropped capture must leave a trace,
        // not just an absent "auto-captured" line. grep "ledger: capture deduped".
        tracing::info!(
            session = %session_name,
            window_s,
            "ledger: identical capture retry deduped within {window_s}s"
        );
        return Ok(None);
    }
    // AF-568: the window above is sized for a TRANSPORT RETRY and is also the only
    // guard on the STEERING delivery path, whose whole purpose is to wait for the
    // lane's next turn boundary. One broadcast on 2026-09-07 was enqueued at 18:09
    // and steering-delivered at 18:26; at 17 minutes the 45s window correctly saw
    // nothing and minted a second card for the same prompt. 46 of 56 lanes got a
    // duplicate that way and two got three, because the delay a window has to
    // tolerate here is however long a lane takes to reach a boundary, which is
    // unbounded by design and so cannot be tuned.
    //
    // So dedupe against the table the mint itself writes, with no time box while
    // the card is still open. `cmd_history` cannot answer this: the duplicates have
    // no row of their own, since the linking UPDATE claims the most recent UNCARDED
    // row for the text and the direct delivery already claimed the only one.
    if let Some(open_id) =
        crate::db::board_store::open_capture_with_desc(conn, session_name, &captured_desc)?
    {
        // Two-fix rule: name the SURVIVOR, so a wrongly suppressed distinct prompt
        // is a line someone can find rather than an absent card nobody can.
        // grep "ledger: capture duplicates an open card".
        tracing::info!(
            session = %session_name,
            open_card = %open_id,
            "ledger: capture duplicates an open card for the same prompt; not minting a second (AF-568)"
        );
        return Ok(None);
    }
    // Delivery records work; it does not prove the lane switched away from
    // its current card. Keep follow-ups visible without claiming concurrent
    // execution or redispatching a prompt the worker already received.
    let (active_count, active_card): (i64, Option<String>) = conn.query_row(
        "SELECT COUNT(*), MIN(id) FROM issues WHERE session=?1 AND status='doing' AND deleted IS NULL AND COALESCE(archived,0)=0",
        [session_name], |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let capture_status = if active_count > 0 { "backlog" } else { "doing" };
    let needs_self = amux_core::board::title_needs_self_description(&title);
    let mut row = crate::db::board_store::create_issue(
        conn,
        &crate::db::board_store::NewIssue {
            acceptance_criteria: None,
            next_action: None,
            title,
            desc: captured_desc,
            // Neither Doing nor triggered Backlog is redispatched (AMUX-2613).
            // Only the first capture may establish the lane's execution claim.
            status: capture_status.into(),
            session: Some(session_name.to_string()),
            // AF-699: a peer-relay REPLY carrying no ask is not code work and
            // cannot close on "implemented and merged".
            item_type: amux_core::board::item_type_for_capture(body).into(),
            creator: "amux".into(),
            owner_type: "agent".into(),
            due: None,
            due_time: None,
            reviewer: None,
            shepherd: None,
            gate: vec![],
            depends_on: vec![],
            tags: if needs_self.is_some() {
                vec!["needs-self-description".to_string()]
            } else {
                vec![]
            },
            // Not an ask: this producer files ordinary cards, and a card
            // filed into needsyou without one is what AMUX-3929 is about.
            ask_type: None,
            ask_question: None,
            ask_unblocks: None,
            ask_actor: None,
            // AF-367: an auto-captured human prompt — the population AF-367 is about.
            source: Some("capture".into()),
            requested_by: None,
            callback_session: None,
            callback_prompt: None,
        },
        now_ms / 1000,
    )?;
    if active_count > 0 {
        row.source_ref =
            Some("Already delivered owner follow-up; claim explicitly when switching work".into());
        row.next_action = Some("Read the delivered prompt and claim this card when executing it; do not resend the prompt".into());
        tracing::info!(session = session_name, card = %row.id, ?active_card,
            measured = true, n_considered = active_count,
            verdict = "capture_pending_active_claim",
            "owner follow-up captured in backlog; existing Doing claim retained (AMUX-4228)");
    }
    let stamp = chrono::Local::now().format("%H:%M").to_string();
    row.log = Some(crate::db::board_store::append_log(
        row.log.as_deref(),
        &stamp,
        "capture: session prompt",
    ));
    if let Some(reason) = needs_self {
        row.log = Some(crate::db::board_store::append_log(
            row.log.as_deref(),
            &stamp,
            &format!("capture: title needs self-description — {reason}"),
        ));
    }
    crate::db::board_store::save_patched(conn, &mut row)?;
    // `notified` is outside save_patched's SET list; set it so the assignment
    // notifier never re-announces a prompt the worker already received live.
    conn.execute(
        "UPDATE issues SET notified = 1 WHERE id = ?1",
        rusqlite::params![row.id],
    )?;
    Ok(Some(row))
}

#[derive(Debug, Clone)]
pub(super) struct CaptureAssociation {
    pub(super) row: crate::db::board_store::IssueRow,
    pub(super) created: bool,
}
