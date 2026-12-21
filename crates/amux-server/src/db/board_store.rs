//! Board store: the Python `issues` table <-> core [`Task`] interop shim
//! (Phase 2, RR-0049/RR-0053/RR-0055; strangler-fig rule from the plan).
//!
//! THE RUST API READS AND WRITES THE SAME ROWS THE PYTHON SERVER SERVES.
//! Phase 11's rollback requirement is that the Python server keeps working
//! against this DB at any moment, so every mapping here preserves the Python
//! vocabulary byte-for-byte:
//!
//! - `issues.id` is the wire id ("AMUX-123"). Core [`TaskId`]s are derived
//!   deterministically from it ([`internal_id`]) and never persisted.
//! - `status` is stored in the Python spelling (`needsyou`, not `needs_you`).
//!   Reads accept both; writes preserve whatever spelling the row already
//!   used ([`status_to_db`]) so a Rust write never rewrites Python's
//!   vocabulary in shared rows.
//! - `created`/`updated` are unix INTEGER seconds (0001_baseline: `created
//!   INTEGER NOT NULL`), never RFC3339 strings.
//! - `log` is the append-only history; lines are `` `HH:MM` <text> ``
//!   exactly as `_append_board_log` writes them ([`append_log`]).
//! - id minting replicates `_next_issue_id` / `_prefix_from_session` over
//!   the shared `issue_counters` table, so the two servers can never mint
//!   colliding ids.
//! - `deleted IS NULL` (soft delete) is filtered in EVERY query, and
//!   [`save_patched`] deliberately never touches Python-owned columns it
//!   does not model (`creator`, `created`, `notified`, `gcal_event_id`,
//!   `deleted`).

use amux_core::board::{Gate, GateCriterion, ItemType, Task, TaskStatus};
use amux_core::events::Actor;
use amux_core::ids::{GateId, TaskId};
use amux_core::verification::VerifierKind;
use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::HashSet;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Ids: semantic ("AMUX-123") on the wire and in the DB, TaskId internally
// ---------------------------------------------------------------------------

/// FNV-1a 64-bit. Stable, dependency-free; collisions across a board-sized
/// id space are negligible and would only affect in-memory graph checks.
fn fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// INTEROP SHIM (Phase 11 migrates ids): derive the internal core [`TaskId`]
/// deterministically from the semantic `issues.id`. The semantic id is the
/// only identity that exists in the shared DB and on the wire; the core state
/// machine and graph helpers want `TaskId`s, so we mint one per semantic id
/// via a fixed hash (timestamp part 0 so the mapping is pure). Never persist
/// these — the row keeps the semantic id, and API payloads always use it.
pub fn internal_id(semantic: &str) -> TaskId {
    TaskId::from_ulid(ulid::Ulid::from_parts(0, u128::from(fnv64(semantic))))
}

/// Deterministic [`GateId`] for the synthesized ack-gate on a target status —
/// same shim as [`internal_id`]: stable so `why_blocked` output is
/// reproducible (ethos rule 4), never persisted.
fn gate_id_for(target: TaskStatus) -> GateId {
    GateId::from_ulid(ulid::Ulid::from_parts(
        0,
        u128::from(fnv64(&format!("board-gate:{}", db_status_spelling(target)))),
    ))
}

// ---------------------------------------------------------------------------
// Status vocabulary: Python spellings <-> TaskStatus
// ---------------------------------------------------------------------------

/// Parse a stored/requested status into core vocabulary. Accepts BOTH
/// `needsyou` (the Python DB spelling — see amux-server.py's
/// `('needsyou','review','blocked','backlog')` queries) and core's
/// serde spelling `needs_you`, plus the Python `_STATUS_ALIASES` synonyms,
/// so a row written by either server parses on both sides.
pub fn parse_status(raw: &str) -> Option<TaskStatus> {
    match raw.trim().to_lowercase().as_str() {
        "backlog" => Some(TaskStatus::Backlog),
        "todo" => Some(TaskStatus::Todo),
        "doing" | "wip" | "in_progress" | "inprogress" => Some(TaskStatus::Doing),
        "review" | "in_review" | "inreview" | "in review" => Some(TaskStatus::Review),
        "needsyou" | "needs_you" => Some(TaskStatus::NeedsYou),
        "blocked" => Some(TaskStatus::Blocked),
        "done" | "resolved" | "complete" | "completed" | "closed" => Some(TaskStatus::Done),
        "verified" => Some(TaskStatus::Verified),
        "discarded" => Some(TaskStatus::Discarded),
        "armed" => Some(TaskStatus::Armed),
        "quarantined" => Some(TaskStatus::Quarantined),
        _ => None,
    }
}

/// The DB spellings a card can hold while A LANE CAN STILL ACT ON IT, as a
/// SQL-ready quoted list.
///
/// DERIVED from `TaskStatus::claims_live_work`, so a status added to the enum
/// joins every query automatically (AF-555's lesson: a predicate every consumer
/// must reimplement is a predicate that will be wrong somewhere).
///
/// AMUX-4801. Five call sites in autofix.rs hand-wrote the INVERSE of this as
/// `status NOT IN ('done','verified','discarded')`, and that literal is wrong
/// in two ways a reader cannot see:
///
/// 1. It counts `armed` and `quarantined` as live. A lane cannot act on
///    either: `is_dormant` says an armed card waits for an event and is never
///    auto-picked, and a quarantined card is parked FOR THE OWNER by
///    `amux board fail`. Those sites' own comment says "only cards a lane can
///    still act on count", so the literal contradicts the sentence above it,
///    and a quarantined card silently suppressed re-filing of a live fault.
/// 2. `NOT IN` is open-world: any status outside the three, including a legacy
///    spelling, reads as LIVE. The board holds exactly one such card, MVS-163
///    at `resolved`, which `parse_status` maps to Done. The literal calls it
///    live; this list correctly does not.
///
/// Safe to interpolate: every element is a fixed ASCII identifier from the
/// enum, never user input, and a test pins that.
pub fn live_work_status_list() -> String {
    amux_core::board::TaskStatus::ALL
        .iter()
        .filter(|s| s.claims_live_work())
        .map(|s| format!("'{}'", db_status_spelling(*s)))
        .collect::<Vec<_>>()
        .join(",")
}

/// The Python DB spelling for each status (what a FRESH write uses). Note
/// `needsyou` — the live board's own spelling, NOT core's `needs_you`.
pub fn db_status_spelling(s: TaskStatus) -> &'static str {
    match s {
        TaskStatus::Backlog => "backlog",
        TaskStatus::Todo => "todo",
        TaskStatus::Doing => "doing",
        TaskStatus::Review => "review",
        TaskStatus::NeedsYou => "needsyou",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Done => "done",
        TaskStatus::Verified => "verified",
        TaskStatus::Discarded => "discarded",
        TaskStatus::Armed => "armed",
        TaskStatus::Quarantined => "quarantined",
    }
}

/// The string to WRITE for `target`, given the raw spelling currently in the
/// row: if the row already spells this status (e.g. a legacy `needs_you`
/// written by hand), keep that exact spelling — do not rewrite Python's
/// vocabulary in shared rows. Otherwise use the Python default spelling.
pub fn status_to_db(target: TaskStatus, prior_raw: &str) -> String {
    if parse_status(prior_raw) == Some(target) {
        prior_raw.to_string()
    } else {
        db_status_spelling(target).to_string()
    }
}

// ---------------------------------------------------------------------------
// Item types
// ---------------------------------------------------------------------------

/// The Python `_ITEM_TYPES` tuple, verbatim (order preserved for the
/// `valid_types` field the CLI prints).
pub const KNOWN_TYPES: [&str; 12] = [
    "code",
    "escalation",
    "blocker",
    "investigation",
    "ops",
    "research",
    "chore",
    "doc",
    "tripwire",
    "watch",
    // Grouping container (AMUX-2992). NOTE: this list duplicates
    // `ItemType::ALL` and must be kept in step with it by hand — the enum's own
    // doc calls that out; a future cleanup should derive one from the other.
    "epic",
    // AF-323. Added because the board was already STORING it: five live cards
    // carried `type: decision` while this very list made the create path refuse
    // it, so two components disagreed about the same fact and the disagreement
    // was load-bearing — an unlisted type falls through `core_item_type` to
    // `Code`, the strictest gate, and those five cards could not be closed
    // honestly by anyone.
    "decision",
];

/// Core [`ItemType`] for GATE purposes. Unknown/legacy strings map to `Code`
/// — the strictest gate — matching Python's `_item_type_gate` fallthrough
/// ("never silently weaken a gate"). The raw string itself stays on the row
/// and in API payloads; this mapping is only ever used to derive gates and
/// drive the state machine.
pub fn core_item_type(raw: &str) -> ItemType {
    match raw.trim().to_lowercase().as_str() {
        "escalation" => ItemType::Escalation,
        "blocker" => ItemType::Blocker,
        "investigation" => ItemType::Investigation,
        "ops" => ItemType::Ops,
        "research" => ItemType::Research,
        "chore" => ItemType::Chore,
        "doc" => ItemType::Doc,
        "tripwire" => ItemType::Tripwire,
        "watch" => ItemType::Watch,
        "epic" => ItemType::Epic,
        "decision" => ItemType::Decision,
        _ => ItemType::Code,
    }
}

// ---------------------------------------------------------------------------
// Gates: the Python type-derived tables, ported verbatim
// ---------------------------------------------------------------------------

/// Default gate criteria for (item type, target status) — the Python tables
/// ported EXACTLY (amux-server.py `_TYPE_GATES` + the `statuses.gate`
/// bootstrap seeds that `code` falls through to). Strings must stay
/// byte-identical: `gate_checked` acks are matched by exact string against
/// these on BOTH servers, so a drifted criterion here would make an ack
/// minted against one server unusable against the other.
///
/// This is the FLOOR of the precedence ladder — the scoped tiers
/// (card > worker > group > global column) live in
/// [`effective_gate_scoped`] and land here only when nothing above matched.
/// The one GLOBAL `done` constraint (owner, 2026-08-17): a card cannot be
/// marked done without pointing at the artifact it produced. It sits ALONGSIDE
/// the type/scope gate ladder, not inside it — the type-derived criteria are
/// satisfied by an honest ack, but this one is MACHINE-VALIDATED in the board
/// handler against the card's own text (`has_asset_link`), so `gate_ack` cannot
/// fake it and only a real link satisfies it (ethos rule 7: a check that cannot
/// fail is theatre). This constant is the human-facing LABEL for it, shown in
/// `/api/board/contract`. It is on by default everywhere and overridable per
/// worker / group / global through the environment primitive
/// (`AMUX_DONE_LINK_REQUIRED=0`), resolved worker > group > global — the same
/// ladder every scoped setting uses, so the override is not a second spelling
/// of "scoped policy".
pub const ASSET_LINK_CRITERION: &str =
    "Link to the created asset is on the card (URL, file path, commit, or #PR)";

/// The env key that turns the global done-link constraint off for a scope.
pub const DONE_LINK_REQUIRED_KEY: &str = "AMUX_DONE_LINK_REQUIRED";

/// Whether the done-link constraint applies to a card owned by `session`.
/// Default ON; a worker (or its group, or global) opts out with
/// `AMUX_DONE_LINK_REQUIRED` in {0,false,off,no}. Resolved through the same
/// worker > group > global env ladder as every other scoped setting, so the
/// override lives in the environment primitive rather than a new store. An
/// unowned card (no session) always gets the global default. Called by the
/// board handler to decide whether to validate a link before allowing `done`.
pub fn done_link_required(session: Option<&str>) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }
    // A PROCESS-ENV override wins: `AMUX_DONE_LINK_REQUIRED` in ~/.amux/server.env
    // (loaded into process env at startup) is the global operator switch, and it
    // is also how the test rigs turn the gate off for the mechanics/lifecycle
    // suites that are not testing it. Unset falls through to the per-worker /
    // group / global scope FILES below.
    // Process env, then worker > group > global (environment::REGISTRY).
    match crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), DONE_LINK_REQUIRED_KEY) {
        Some(v) => !is_off(&v),
        None => true,
    }
}

/// Scope key for the AF-321 evidence requirement on `done`.
pub const DONE_EVIDENCE_REQUIRED_KEY: &str = "AMUX_DONE_EVIDENCE_REQUIRED";

/// Is the AF-321 evidence requirement enforced for `session`?
///
/// Same resolver shape as [`done_link_required`] on purpose: process env wins
/// (the operator switch in `~/.amux/server.env`, and how the test rigs that are
/// not testing this gate turn it off), then the worker > group > global scope
/// files. Default ON — an advisory rule that loses to the mechanism is exactly
/// what this card is about, and ethos rule 1 asks for opt-out, not opt-in.
pub fn done_evidence_required(session: Option<&str>) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }
    // Process env, then worker > group > global (environment::REGISTRY).
    match crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), DONE_EVIDENCE_REQUIRED_KEY) {
        Some(v) => !is_off(&v),
        None => true,
    }
}

/// Why a piece of evidence was refused, or that it was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceVerdict {
    /// Names an artifact: a command, path, URL, sha or #N.
    Ok,
    /// Nothing recorded at all.
    Missing,
    /// Prose with nothing to check: "implemented", "done", "fixed it".
    NoArtifact,
    /// `none:` with no reason after it. The escape exists, but an unexplained
    /// escape is the thing it is meant to prevent.
    UnexplainedNone,
}

/// Does `text` say what was actually run or produced?
///
/// Accepts three shapes:
///   1. anything [`has_asset_link`] recognises (URL, repo path, sha, `#N`);
///   2. a shell invocation — a line starting `$ `, or fenced/backticked text;
///   3. the honest no-artifact answer `none: <reason>`.
///
/// (3) is not a loophole, it is ethos rule 3: an escalation that closed because
/// the owner decided, or a watch that stood down, produces no artifact, and a
/// gate with no truthful path in a legitimate state forces a lie. It is stored
/// verbatim so `evidence LIKE 'none:%'` counts them, which is the difference
/// between an escape and a blind spot.
pub fn evidence_verdict(text: &str) -> EvidenceVerdict {
    let t = text.trim();
    if t.is_empty() {
        return EvidenceVerdict::Missing;
    }
    if let Some(rest) = t.strip_prefix("none:").or_else(|| t.strip_prefix("NONE:")) {
        // A reason, not a shrug. "none: n/a" is 3 chars and says nothing, so
        // require enough words that someone had to think.
        return if rest.split_whitespace().count() >= 3 {
            EvidenceVerdict::Ok
        } else {
            EvidenceVerdict::UnexplainedNone
        };
    }
    if has_asset_link(t) {
        return EvidenceVerdict::Ok;
    }
    // A command: `$ cargo test`, or anything backticked/fenced.
    if t.contains('`') || t.lines().any(|l| l.trim_start().starts_with("$ ")) {
        return EvidenceVerdict::Ok;
    }
    EvidenceVerdict::NoArtifact
}

/// Scope key for MO-4426: a fix or regression card names its test file.
pub const DONE_FIX_NEEDS_TEST_KEY: &str = "AMUX_DONE_FIX_NEEDS_TEST";

/// Does a card's title or evidence claim it fixed something or closes a
/// regression? Word-bounded, so "prefix" and "fixture" do not count.
pub fn claims_fix(title: &str, evidence: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)\b(fix|fixes|fixed|regression|regressed)\b").unwrap());
    re.is_match(title) || re.is_match(evidence)
}

/// Does the text name a test file by path? A token counts when it is a path
/// (has a `/` or a file extension) and either sits under a tests/spec/e2e
/// directory or has a test-shaped file name.
pub fn names_test_file(text: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || "`'\"()[],;".contains(c)).any(|tok| {
        let path = tok.split(':').next().unwrap_or("");
        let (dirs, file) = path.rsplit_once('/').unwrap_or(("", path));
        let Some((stem, ext)) = file.rsplit_once('.') else { return false };
        if stem.is_empty() || ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return false;
        }
        let in_test_dir = format!("/{dirs}/").split('/').any(|d| matches!(d, "test" | "tests" | "__tests__" | "spec" | "specs" | "e2e"));
        in_test_dir
            || stem.starts_with("test_")
            || stem.starts_with("test-")
            || stem.ends_with("_test")
            || stem.ends_with(".test")
            || stem.ends_with(".spec")
    })
}

/// Scope key for the AF-318 typed-ask requirement on `needsyou`.
pub const NEEDSYOU_ASK_REQUIRED_KEY: &str = "AMUX_NEEDSYOU_ASK_REQUIRED";

/// The five kinds of human act a card can be waiting on.
///
/// Five, and closed. An open vocabulary would re-admit the 227 cards this gate
/// exists to keep out: every one of them could be described in free text, and
/// none of them fits any of these without saying something untrue. That is the
/// point — a card whose block does not name a human ACT is not blocked on a
/// human, it is a card someone stopped working on.
///
/// `judgment` is the deliberate soft one and it is still not a catch-all: it
/// means a call only the owner's taste can settle, which is a real category
/// (ethos rule 3 wants a truthful path for it) and NOT "I would like a second
/// opinion".
pub const ASK_TYPES: [&str; 7] = [
    "budget",
    "customer_outbound",
    "decision",
    "access",
    "credential",
    "external",
    "judgment",
];

/// What each type means, printed in the refusal so the reader picks correctly
/// on the first try rather than by guessing at five bare words.
pub const ASK_TYPE_HELP: [(&str, &str); 7] = [
    ("budget", "increase spend or exceed an authorized budget"),
    ("customer_outbound", "send customer communication without existing authorization"),
    ("decision", "a choice only the owner can make — direction, priority, or a trade-off with no right answer"),
    ("access", "you cannot reach something: a repo, a console, an environment, a person"),
    ("credential", "a secret, token, key or sign-in only the owner can supply"),
    ("external", "waiting on a third party — a vendor, a support ticket, another company's deploy"),
    ("judgment", "a call only the owner's taste settles: is this good enough, does this read right"),
];

/// Is the AF-318 typed-ask requirement enforced for `session`?
///
/// Same resolver as [`done_link_required`] and [`done_evidence_required`]:
/// process env wins, then worker > group > global scope. Default ON.
pub fn needsyou_ask_required(session: Option<&str>) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }
    // Process env, then worker > group > global (environment::REGISTRY).
    match crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), NEEDSYOU_ASK_REQUIRED_KEY) {
        Some(v) => !is_off(&v),
        None => true,
    }
}

/// Scoped authorization categories, independent of whether the question is well
/// formed. `*` is the explicit legacy policy. Existing deployments keep it until
/// the owner selects a global/group/worker policy; no worker can silently infer
/// a budget grant from the absence of a typed question.
pub fn approval_types(session: Option<&str>) -> Vec<String> {
    // AMUX_NEEDS_YOU=0 (owner, 2026-12-14: "there should be no needs:you ... an amux-wide,
    // group-wide, and worker-wide configuration"): no category is open, so every park in this
    // scope is refused with "proceed", by the same gate that enforces AMUX_APPROVAL_TYPES.
    if needs_you_off(session) {
        return Vec::new();
    }
    let configured = crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), "AMUX_APPROVAL_TYPES")
        .unwrap_or_else(|| "*".into());
    configured
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}
/// Is needs-you switched off for `session` (AMUX_NEEDS_YOU=0 at its worker, a group or global)?
pub fn needs_you_off(session: Option<&str>) -> bool {
    crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), "AMUX_NEEDS_YOU")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

pub fn approval_type_allowed(session: Option<&str>, kind: &str) -> bool {
    let allowed = approval_types(session);
    allowed
        .iter()
        .any(|s| s == "*" || s == &kind.trim().to_ascii_lowercase())
}

/// Boards are self-contained by default. Legacy cooperative workspaces can
/// explicitly opt in through the same worker/group/global setting resolver.
pub fn board_delegation_allowed(session: Option<&str>) -> bool {
    let value = crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), "AMUX_BOARD_DELEGATION");
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"))
}

/// The board a card belongs to for dependency purposes. Worker boards
/// (including the unassigned board) remain self-contained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardOwner {
    /// Legacy orchestration boards explicitly share a configured hub. Their
    /// executor may change without erasing ordering edges or moving roll-ups.
    Orchestration(String),
    Worker(Option<String>),
}
impl BoardOwner {
    pub fn new(session: Option<&str>) -> Self {
        let worker = session.filter(|s| !s.is_empty());
        let hub = worker.and_then(orchestration_owner);
        hub.map(Self::Orchestration).unwrap_or_else(|| Self::Worker(worker.map(str::to_owned)))
    }
    pub fn of(row: &IssueRow) -> Self {
        Self::new(row.session.as_deref())
    }
    fn label(&self) -> String {
        match self {
            Self::Orchestration(hub) => format!("orchestration:{hub}"),
            Self::Worker(worker) => worker.clone().unwrap_or_else(|| "unassigned".into()),
        }
    }
}

/// Both ends must opt into the contract and name the same live hub. An
/// isolated worker never joins this board, even with stale group settings.
fn orchestration_owner(lane: &str) -> Option<String> {
    let home = crate::config::amux_home();
    if crate::api::session_verbs::session_is_isolated(lane)
        || !crate::api::contract::enabled_for(&home, lane) {
        return None;
    }
    let hub = crate::api::contract::lane_setting(&home, lane, crate::api::contract::HUB)?;
    let hub = hub.trim().trim_matches('"');
    if !crate::api::session_verbs::valid_session_name(hub)
        || crate::api::session_verbs::session_is_isolated(hub)
        || !crate::api::contract::enabled_for(&home, hub) {
        return None;
    }
    let root = crate::api::contract::lane_setting(&home, hub, crate::api::contract::HUB)?;
    (root.trim().trim_matches('"') == hub).then(|| hub.to_string())
}

/// Dependencies must share durable ownership; assignment is not ownership.
pub fn foreign_dependencies(
    conn: &Connection,
    owner: &BoardOwner,
    deps: &[String],
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut foreign = Vec::new();
    for id in deps {
        let target = conn
            .query_row(
                "SELECT session FROM issues WHERE id=?1 AND deleted IS NULL",
                [id],
                |r| Ok(BoardOwner::new(r.get::<_, Option<String>>(0)?.as_deref())),
            )
            .optional()?;
        match target {
            Some(target) if &target == owner => {}
            Some(target) => foreign.push((id.clone(), target.label())),
            None => foreign.push((id.clone(), "missing".into())),
        }
    }
    Ok(foreign)
}

/// Ownership changes must preserve incoming edges as well as outgoing ones.
pub fn foreign_dependents(
    conn: &Connection,
    id: &str,
    owner: &BoardOwner,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT i.id,i.session FROM issues i, \
         json_each(CASE WHEN json_valid(i.depends_on) THEN i.depends_on ELSE '[]' END) d \
         WHERE i.deleted IS NULL AND d.value=?1 ORDER BY i.id",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            BoardOwner::new(r.get::<_, Option<String>>(1)?.as_deref()),
        ))
    })?;
    let mut foreign = Vec::new();
    for row in rows {
        let (id, target) = row?;
        if &target != owner {
            foreign.push((id, target.label()));
        }
    }
    Ok(foreign)
}

/// Validate a batch against its final ownership, so connected migrations are
/// atomic while outside incoming dependents cannot be stranded by reassignment.
pub fn validate_owner_changes(
    conn: &Connection,
    changes: &[(String, BoardOwner)],
) -> rusqlite::Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let owners: std::collections::HashMap<_, _> = changes
        .iter()
        .map(|(id, owner)| (id.as_str(), owner))
        .collect();
    let ids = serde_json::to_string(&owners.keys().collect::<Vec<_>>()).unwrap();
    let mut q=conn.prepare("SELECT i.id,d.value FROM issues i,json_each(CASE WHEN json_valid(i.depends_on) THEN i.depends_on ELSE '[]' END) d WHERE i.deleted IS NULL AND (i.id IN (SELECT value FROM json_each(?1)) OR d.value IN (SELECT value FROM json_each(?1)))")?;
    for edge in q.query_map([ids], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (source, target) = edge?;
        let read_owner = |id: &str| -> rusqlite::Result<Option<BoardOwner>> {
            let stored = conn
                .query_row(
                    "SELECT session FROM issues WHERE id=?1 AND deleted IS NULL",
                    [id],
                    |r| Ok(BoardOwner::new(r.get::<_, Option<String>>(0)?.as_deref())),
                )
                .optional()?;
            Ok(stored.map(|old| owners.get(id).map(|v| (*v).clone()).unwrap_or(old)))
        };
        let left = read_owner(&source)?;
        let right = read_owner(&target)?;
        if left.is_none() || right.is_none() || left != right {
            refuse_dependency_write(
                &source,
                &[(
                    target,
                    right.map(|v| v.label()).unwrap_or_else(|| "missing".into()),
                )],
            )?;
        }
    }
    Ok(())
}

fn refuse_dependency_write(card: &str, edges: &[(String, String)]) -> rusqlite::Result<()> {
    if edges.is_empty() {
        return Ok(());
    }
    tracing::warn!(marker="cross_board_dependency_refused", card, dependencies=?edges,
        measured=true, n_considered=edges.len(), "storage refused a dependency graph crossing worker board ownership");
    Err(rusqlite::Error::InvalidParameterName(format!(
        "cross_board_dependency_forbidden: {card}: {edges:?}"
    )))
}

/// Guard the shared write path, including board-drive and internal assignments.
/// Legacy bad edges may still receive evidence and be removed incrementally;
/// new edges, ownership changes and reopening a terminal card are checked.
fn validate_dependency_update(conn: &Connection, row: &IssueRow) -> rusqlite::Result<()> {
    let Some(previous) = get_issue(conn, &row.id)? else {
        return Ok(());
    };
    let owner = BoardOwner::of(row);
    let owner_changed = BoardOwner::of(&previous) != owner;
    let status = previous.status;
    let item_type = previous.item_type;
    let old_deps = previous.depends_on;
    let reopened = execution_is_terminal(&status, &item_type)
        && !execution_is_terminal(&row.status, &row.item_type);
    let added: Vec<String> = row
        .depends_on
        .iter()
        .filter(|d| owner_changed || reopened || !old_deps.contains(d))
        .cloned()
        .collect();
    refuse_dependency_write(&row.id, &foreign_dependencies(conn, &owner, &added)?)?;
    if owner_changed {
        refuse_dependency_write(&row.id, &foreign_dependents(conn, &row.id, &owner)?)?;
    }
    Ok(())
}

/// Why a typed ask was refused, or that it was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskVerdict {
    /// Names a type, a question and what ends the block.
    Ok,
    /// No `ask_type` at all — the untyped move this gate exists to refuse.
    NoType,
    /// An `ask_type` outside the closed vocabulary.
    UnknownType,
    /// No specific person/external actor, or a generic placeholder.
    NoActor,
    /// No question, or too short to be one.
    NoQuestion,
    /// Prose was supplied, but it is not actually phrased as a question.
    NotAQuestion,
    /// No statement of what ends the block.
    NoUnblocks,
}

/// A sentence, not a shrug. Three words is the floor at which someone has had
/// to think about the reader; "n/a", "blocked", "ask the owner" all fall under it,
/// and all three are real specimens from the 445.
fn is_a_sentence(s: &str) -> bool {
    s.split_whitespace().count() >= 3
}

/// Does this card say who is being asked what, and what ends the block?
pub fn ask_verdict(actor: &str, ask_type: &str, question: &str, unblocks: &str) -> AskVerdict {
    let t = ask_type.trim().to_ascii_lowercase();
    if t.is_empty() {
        return AskVerdict::NoType;
    }
    if !ASK_TYPES.contains(&t.as_str()) {
        return AskVerdict::UnknownType;
    }
    let actor = actor.trim().to_ascii_lowercase();
    if actor.is_empty()
        || matches!(
            actor.as_str(),
            "human" | "user" | "owner" | "someone" | "you" | "me"
        )
    {
        return AskVerdict::NoActor;
    }
    if !is_a_sentence(question) {
        return AskVerdict::NoQuestion;
    }
    if !question.contains('?') {
        return AskVerdict::NotAQuestion;
    }
    if !is_a_sentence(unblocks) {
        return AskVerdict::NoUnblocks;
    }
    AskVerdict::Ok
}

// ---------------------------------------------------------------------------
// The continuation contract (AMUX-3946)
// ---------------------------------------------------------------------------

pub const CONTINUATION_REQUIRED_KEY: &str = "AMUX_CONTINUATION_REQUIRED";

/// Is the continuation gate on for this lane?
///
/// OPT-IN, which is the one place this deliberately departs from ethos rule 1's
/// "prefer opt-out". The rule's question is who receives a capability by
/// default; this is a COST, and it lands on 52 lanes at once. amux opts in
/// first and eats it, per the dogfooding rule, and the default flips once there
/// is a measurement rather than a guess about what it costs.
///
/// THE MEASUREMENT EXISTS NOW (2026-08-31, AF-355). It says do not flip yet, and
/// the reason is that the two doors cost different amounts:
///
/// * The MANUAL door (`board.rs`, on the transition) costs one extra
///   `amux board next` per future claim, and nothing up front — cards already in
///   `doing` are not re-gated. Cheap.
/// * AUTO-PICKUP (`board_drive.rs`) SKIPS a card whose next_action is not Ok.
///   Measured across /api/board: 10 of 2042 cards carry a next_action at all,
///   all ten written by the one lane that has the gate on, and 4 of 1220
///   pickup-eligible cards would pass. Flipping the default makes pickup skip
///   ~1216 of 1220 and every lane on the drive loop goes idle.
///
/// That circularity is the finding: lanes do not write the field because the gate
/// is off, and the gate cannot go on until they do. So "just flip it" and "leave
/// it" are both wrong, and the way through is to turn it on for a few lanes with
/// active backlogs and measure idle time against a matched set that stays off.
///
/// The tempting shortcut — gate the manual door fleet-wide, leave pickup open —
/// is the same-card-opposite-answers defect that `board_drive.rs`'s own comment
/// rejects (AMUX-3929's shape). Named here so it is not re-derived.
///
/// Structured exactly like `needsyou_ask_required` so the two cannot drift:
/// env var wins, then the per-lane scoped setting. Only the DEFAULT differs,
/// and it differs on purpose.
pub fn continuation_required(session: Option<&str>) -> bool {
    fn is_on(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    }
    // Process env, then worker > group > global (environment::REGISTRY).
    match crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), CONTINUATION_REQUIRED_KEY) {
        Some(v) => is_on(&v),
        None => false,
    }
}

/// Why a claim was refused for want of a continuation, or that it was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationVerdict {
    /// Carries a next action a stranger could act on.
    Ok,
    /// Nothing at all in `next_action`.
    Missing,
    /// Present but not a sentence: "wip", "continue", "n/a".
    NotASentence,
}

/// Does this card say what the next actor should DO?
///
/// NO AUTO-SEED, and this is a correction to the plan as first written. Seeding
/// `next_action` from the card's own `desc` would make the gate satisfiable
/// without anyone thinking about the reader, which converts an enforcing gate
/// into a warn-only one with extra steps. AMUX-3854 is the proof: its desc is
/// "make it so this is all automatic", so a desc-seed would have produced
/// exactly the useless next action this gate exists to refuse, and it would
/// have looked like content.
///
/// AF-241 is a live card about dashboard toggles that control nothing. A gate
/// that anything can satisfy becomes one of those.
///
/// The floor is three words, borrowed from `is_a_sentence` above rather than
/// re-spelled, because the specimens are the same shape ("wip", "continue",
/// "still working on it" is four and passes, which is the honest edge: this
/// gate can force a sentence, not sincerity).
///
/// Deliberately NO upper bound. A length ceiling would be enforced by
/// truncation, and truncating the one field whose job is to survive the
/// author's context is the opposite of the point. The 300-800 token budget is
/// documented guidance in the migration, not a check.
pub fn continuation_verdict(next_action: &str) -> ContinuationVerdict {
    if next_action.trim().is_empty() {
        return ContinuationVerdict::Missing;
    }
    if !is_a_sentence(next_action) {
        return ContinuationVerdict::NotASentence;
    }
    ContinuationVerdict::Ok
}

/// Does entering `status` require a continuation?
///
/// SCOPED TO `doing` FOR NOW, and the narrowness is deliberate. `doing` is the
/// state where the gap actually bites: a lane claims a card, works, stops, and
/// the next reader has nothing. `review` already carries a reviewer and a diff,
/// `needsyou` is covered by the typed ask (0037), `backlog` is parked on an
/// external trigger, and terminal states have an outcome instead.
///
/// Widening this is a one-line change and a new cell. Starting wide would have
/// meant refusing transitions in four states on day one for a field nobody has
/// written yet.
pub fn continuation_applies(status: TaskStatus) -> bool {
    matches!(status, TaskStatus::Doing)
}

/// How much else is waiting behind this card (AF-318's owner view).
///
/// Deliberately a COUNT OF DEPENDENTS and not a guess at importance. A card
/// nobody is waiting on can sit for 58 days and cost nothing; a card three
/// lanes are blocked behind costs three lanes a day. The owner's scarce
/// resource is attention, so the ranking has to be by what clearing it
/// RELEASES, which is the one thing the board actually knows.
/// Blast radius for MANY ids in ONE pass.
///
/// AMUX-4618. `needsyou_queue` scored every row with `blast_radius`, which is an
/// N+1 over a query that cannot use an index: `depends_on LIKE '%id%'` has a
/// LEADING wildcard, so the planner answers `SCAN issues` across all 21,592
/// rows. Measured 2026-09-16 on the live board: 52.7ms per call, 257 needsyou
/// rows, 13.6s projected against 12.2-14.3s actually observed on the endpoint.
/// The payload is 26KB, so none of that was serialisation.
///
/// This scans once. Only 223 rows in that population carry a non-empty
/// `depends_on` at all, so the work after the scan is counting a few hundred
/// short JSON arrays.
///
/// AND IT FIXES AN OVER-COUNT. `LIKE '%id%'` is a SUBSTRING match, so
/// `blast_radius("BR-1")` counts a card that depends on BR-18, BR-115, BR-13 or
/// BR-12. Measured on the live board: 26 such collisions among ids that are
/// actually depended on. The score ranks the owner's queue and that queue is
/// capped, so an inflated card can displace a real one. Parsing the JSON and
/// comparing ids exactly removes the whole class.
pub fn blast_radius_many(
    conn: &Connection,
    ids: &[String],
) -> std::collections::HashMap<String, i64> {
    let mut out: std::collections::HashMap<String, i64> =
        ids.iter().map(|i| (i.clone(), 0)).collect();
    if ids.is_empty() {
        return out;
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT depends_on FROM issues WHERE deleted IS NULL AND archived = 0 \
         AND status NOT IN ('done','verified','discarded') \
         AND depends_on IS NOT NULL AND depends_on NOT IN ('','[]')",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
        return out;
    };
    for dep_json in rows.flatten() {
        let deps: Vec<String> = serde_json::from_str(&dep_json).unwrap_or_default();
        for d in deps {
            if let Some(n) = out.get_mut(&d) {
                *n += 1;
            }
        }
    }
    out
}

pub fn blast_radius(conn: &Connection, id: &str) -> i64 {
    let like = format!("%{id}%");
    conn.query_row(
        "SELECT COUNT(*) FROM issues WHERE deleted IS NULL AND archived = 0 \
         AND status NOT IN ('done','verified','discarded') \
         AND depends_on IS NOT NULL AND depends_on LIKE ?1",
        [&like],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// Scope key for the AF-317 per-lane WIP limit on `todo`.
pub const TODO_WIP_LIMIT_KEY: &str = "AMUX_TODO_WIP_LIMIT";

/// How many `todo` cards one lane may hold. 0 disables the limit for that scope.
///
/// Five, because `todo` is the DISPATCH QUEUE and a dispatch queue longer than a
/// lane can work is not a queue, it is a pile.
///
/// THE JUSTIFICATION IS NARROWER THAN AF-317 CLAIMED, corrected here after the
/// first version shipped. That card's "358 todo cards, median age 28.8 days"
/// counted ARCHIVED rows; live it is 88 cards at a median of 0.8 days, so the
/// queue is not old. What survives is depth on a few lanes and the owner's own
/// report: measured 2026-08-30, 22 lanes hold a live todo and 4 are over 5
/// (11, 9, 8, 6). The owner, 2026-08-29: "some workers have an infinite # of
/// growing backlogs and todo then they go idle."
///
/// The limit is a CEILING ON QUEUEING, not on working: `backlog` is unbounded on
/// purpose and is where a card that is real but not next belongs.
pub fn todo_wip_limit(session: Option<&str>) -> i64 {
    let read = |v: String| v.trim().parse::<i64>().ok().filter(|n| *n >= 0);
    // An unparseable process value falls through to the scope files, so this
    // keeps its own ladder over the process value environment::process hands it.
    if let Some(v) = crate::environment::process(TODO_WIP_LIMIT_KEY) {
        if let Some(n) = read(v) {
            return n;
        }
    }
    let lane = match session.filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => return TODO_WIP_LIMIT_DEFAULT,
    };
    crate::api::session_verbs::scoped_setting_in(
        &crate::api::session_verbs::home(),
        lane,
        TODO_WIP_LIMIT_KEY,
    )
    .and_then(read)
    .unwrap_or(TODO_WIP_LIMIT_DEFAULT)
}

/// Default ceiling on a lane's `todo` queue.
///
/// RAISED FROM 5 TO 20 on 2026-08-30, hours after shipping, because the number
/// that justified 5 did not survive. AF-317 asked for "start at 5" against a
/// measured "todo median age 28.8 days" — and that figure counted ARCHIVED
/// cards. Live it is 88 todo cards at a median of 0.8 DAYS. The queues are not
/// stale, so a working limit was the wrong instrument.
///
/// At 5 it fired 16 times in two hours against five lanes, eight of them at
/// `mvs-infra`, which is the single most active board user in the fleet (3,682
/// card events in 34h). Refusing the most productive lane's next card, to
/// enforce a ceiling derived from a statistic that turned out to be an artifact,
/// is a cost with nothing on the other side of it.
///
/// 20 is above every lane's live depth today (max 11, OWNER) so it does not
/// interfere with normal work, and it still catches the pathology the card was
/// actually filed about — the owner, 2026-08-29: "some workers have an infinite #
/// of growing backlogs and todo then they go idle." A ceiling is supposed to be
/// unhit in normal operation; `the_todo_wip_limit_refuses_the_next_card_and_
/// names_what_to_close` pins that it still fires, by setting the env override.
pub const TODO_WIP_LIMIT_DEFAULT: i64 = 20;

/// The predicate the WIP limit counts over.
///
/// Deliberately the SAME shape `board_drive`'s dispatch selector uses
/// (`owner_type='agent'`, real session, dormant types excluded): a limit that
/// counted rows the dispatcher never deals would refuse work over a queue that
/// does not exist. Detector-filed cards have `session IS NULL`, so they are
/// outside this by construction rather than by an exemption someone has to
/// remember — a fault report is never dropped because a lane was full.
const TODO_WIP_WHERE: &str = "session=?1 AND status='todo' AND owner_type='agent' \
     AND deleted IS NULL AND COALESCE(archived,0)=0 \
     AND COALESCE(type,'') NOT IN ('tripwire','watch','epic')";

/// How many `todo` cards this lane is holding, by the same predicate the
/// dispatcher selects from.
pub fn todo_wip_count(conn: &Connection, session: &str, excluding: &str) -> i64 {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM issues WHERE {TODO_WIP_WHERE} AND id <> ?2"),
        rusqlite::params![session, excluding],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// The lane's stalest `todo` cards: id, title, days since anyone touched it.
///
/// This is what the WIP refusal prints, and the choice of ORDER is the point.
/// Sorting by `updated` puts the cards the dispatcher has ALREADY stopped
/// dealing at the top — measured 2026-08-30 over live cards, 4 of the 72 in the
/// dispatch pool are past the 7-day freshness edge, median 9.9 days untouched,
/// and invisible to everyone. So the answer to "what do I close first" is the same list as
/// "what is already not being worked", and the refusal hands over both.
pub fn stalest_todos(conn: &Connection, session: &str, n: usize) -> Vec<(String, String, i64)> {
    let now = crate::config::now_f64();
    let mut out = Vec::new();
    if let Ok(mut st) = conn.prepare(&format!(
        "SELECT id, title, updated FROM issues WHERE {TODO_WIP_WHERE} \
         ORDER BY updated ASC LIMIT ?2"
    )) {
        if let Ok(rows) = st.query_map(rusqlite::params![session, n as i64], |r| {
            let updated: f64 = r.get(2)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                ((now - updated) / 86_400.0) as i64,
            ))
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

/// Scope key for the AF-317 requirement that `blocked` name what it waits on.
pub const BLOCKED_NEEDS_WATCH_KEY: &str = "AMUX_BLOCKED_NEEDS_WATCH";

/// Must a card entering `blocked` name what would unblock it?
pub fn blocked_needs_watch(session: Option<&str>) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }
    // Process env, then worker > group > global (environment::REGISTRY).
    match crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), BLOCKED_NEEDS_WATCH_KEY) {
        Some(v) => !is_off(&v),
        None => true,
    }
}

/// The env keys that tune (or disable) the automatic revisit date. `0` turns
/// the default off for a scope; a positive integer is a number of days.
pub const BACKLOG_REVISIT_DAYS_KEY: &str = "AMUX_BACKLOG_REVISIT_DAYS";
pub const NEEDSYOU_REVISIT_DAYS_KEY: &str = "AMUX_NEEDSYOU_REVISIT_DAYS";

/// How many days ahead to stamp a revisit date on a card entering `target`,
/// or `None` for statuses that do not get one.
///
/// # Why these two statuses have a default and the others do not
///
/// `backlog` and `needsyou` were the only two statuses in the whole vocabulary
/// with NO gate (`default_gates_for` returns `&[]` for both) and no exit any
/// automated loop can produce: `backlog` waits for a trigger, `needsyou` waits
/// for a human. Everything else has a next actor. Measured fleet-wide
/// 2026-08-29, that combination had eaten the board:
///
/// | status     | open cards | with a due date | with any revisit condition |
/// |------------|-----------:|----------------:|---------------------------:|
/// | `backlog`  |        589 |               0 |                34 (6%)     |
/// | `needsyou` |        374 |               2 |                16 (4%)     |
/// | `todo`     |         64 |               - |                    -       |
///
/// 963 of the 1029 open cards (94%) sat in the two statuses nothing drains,
/// against 64 the drive loop can dispatch — and one lane held 219 backlog
/// cards, 147 of them untouched for over two weeks, while reporting idle.
/// That is the state the owner named: "some workers have an infinite # of growing
/// backlogs and todo then they go idle". The drive loop is not at fault and
/// its own trace says so correctly ("its queue is real and its workable queue
/// is empty"); the defect is one level up, in a board that lets a card enter a
/// status from which nothing can ever move it.
///
/// # Why a DEFAULT and not a gate
///
/// The obvious fix is to refuse the transition until the caller names a
/// revisit condition. That would be an opt-in mechanism wearing a gate's
/// clothes: it reaches only the callers who learn the flag, and 96% of current
/// practice would start failing at once (ethos rule 3 — a constraint every
/// legitimate state trips is not a constraint, it is a wall). Stamping a date
/// reaches every card by default and nothing has to be acknowledged, so
/// `gate_ack` cannot fake it and no honest transition is refused (rule 1:
/// prefer opt-out over opt-in).
///
/// The date is the OWNER'S to change and the card carries the stamp in its own
/// log, so a wrong default is visible and one PATCH away from corrected. It
/// never deletes, archives or discards anything — the sweep that would is
/// rule 8's territory and stays the owner's call (AMUX-2499).
pub fn default_revisit_days(target: TaskStatus, session: Option<&str>) -> Option<i64> {
    let (key, fallback) = match target {
        TaskStatus::Backlog => (BACKLOG_REVISIT_DAYS_KEY, 14),
        TaskStatus::NeedsYou => (NEEDSYOU_REVISIT_DAYS_KEY, 3),
        _ => return None,
    };
    let raw = scoped_or_process_env(key, session);
    let days = match raw {
        Some(v) => v.trim().parse::<i64>().ok()?,
        None => fallback,
    };
    (days > 0).then_some(days)
}

/// Read a setting from the process env first (the global operator switch in
/// `~/.amux/server.env`), then the worker > group > global scope ladder — the
/// same resolution order [`done_link_required`] uses, shared rather than
/// re-derived so the two cannot drift.
fn scoped_or_process_env(key: &str, session: Option<&str>) -> Option<String> {
    crate::environment::resolve(crate::environment::Scope::Lane(session.unwrap_or("")), key)
}

/// `YYYY-MM-DD`, `days` from now in LOCAL time — the format every existing
/// `due` value on the board already uses, so a stamped date sorts and compares
/// against a hand-set one by plain string comparison.
pub fn revisit_date(days: i64) -> String {
    (chrono::Local::now() + chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

/// True when `due` is a date that has arrived (today or earlier), by string
/// comparison against today in local time. A malformed or empty `due` is NOT
/// due — an unparseable date must never promote a card, because "I could not
/// read this" and "the date arrived" are different answers (ethos rule 4).
pub fn revisit_arrived(due: Option<&str>, today: &str) -> bool {
    let d = due.unwrap_or("").trim();
    // Exactly `YYYY-MM-DD`: 10 chars, digits and dashes in the right places.
    let ok = d.len() == 10
        && d.as_bytes()[4] == b'-'
        && d.as_bytes()[7] == b'-'
        && d.bytes().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
    ok && d <= today
}

/// Extract every distinct pointer to a produced artifact from worker-authored
/// card text. This is the canonical parser used by BOTH the done-link gate and
/// the card detail response: a reference accepted as proof must not disappear
/// from the UI that is supposed to show that proof.
///
/// Accepted shapes are http(s) URLs, markdown-link targets, absolute or
/// repo-relative file paths (`a/b.ext`), commit-sha-shaped tokens (7..=40 hex),
/// and `#<number>` PR/issue references. Order is stable within each shape and
/// duplicates are removed. Markdown targets are visited first so their clean
/// target wins over the surrounding punctuation a token scan would see.
pub fn asset_refs(text: &str) -> Vec<String> {
    static MARKDOWN: OnceLock<Regex> = OnceLock::new();
    static URL: OnceLock<Regex> = OnceLock::new();
    static NUMBER_REF: OnceLock<Regex> = OnceLock::new();
    let markdown = MARKDOWN
        .get_or_init(|| Regex::new(r#"\[[^\]]*\]\(\s*([^\s\)]+)"#).expect("asset markdown regex"));
    let url = URL.get_or_init(|| Regex::new(r#"https?://[^\s<>\"']+"#).expect("asset url regex"));
    let number_ref =
        NUMBER_REF.get_or_init(|| Regex::new(r"(?:^|\s)(#\d+)\b").expect("asset ref regex"));

    fn file_like_component(part: &str) -> bool {
        if let Some(name) = part.strip_prefix('.') {
            return !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        }
        let Some((stem, ext)) = part.rsplit_once('.') else {
            return false;
        };
        !stem.is_empty()
            && stem
                .chars()
                .any(|c| c.is_ascii_alphabetic() || matches!(c, '_' | '-'))
            && (1..=12).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
    }
    fn ambiguous_joined_files(value: &str) -> bool {
        !value.contains("://")
            && value
                .split('/')
                .filter(|part| !part.starts_with('.') && file_like_component(part))
                .count()
                > 1
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |raw: &str| {
        let clean = raw
            .trim()
            .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'));
        // `plan.md/result-a.txt/result-b.txt` is a prose list missing spaces,
        // not one produced file. Accepting it manufactured a clickable path in
        // the repo that could never exist. A dotted directory is possible, but
        // two file-shaped path components are ambiguous evidence and should be
        // written as separate pointers by the worker.
        if !clean.is_empty() && !ambiguous_joined_files(clean) && seen.insert(clean.to_string()) {
            out.push(clean.to_string());
        }
    };

    for caps in markdown.captures_iter(text) {
        if let Some(target) = caps.get(1) {
            push(target.as_str());
        }
    }
    for m in url.find_iter(text) {
        push(m.as_str());
    }
    for raw in text.split_whitespace() {
        // A compiler/test flag can contain a perfectly file-shaped value, but
        // the flag itself is not a produced asset (`--config=e2e/x.ts` was
        // rendered as a missing file on ATE-37). Keep it out before trimming.
        if raw.starts_with('-') || raw.contains('=') {
            continue;
        }
        let tok = raw.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && c != '/' && c != '.' && c != '_' && c != '-' && c != '~'
        });
        if tok.is_empty() || tok.contains("://") || raw.contains("](") {
            continue;
        }
        if let Some((dir, last)) = tok.rsplit_once('/') {
            if !dir.is_empty() || tok.starts_with('/') {
                let hidden_file = last.strip_prefix('.').is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                });
                let ordinary_file = last.rsplit_once('.').is_some_and(|(stem, ext)| {
                    !stem.is_empty()
                        && stem
                            .chars()
                            .any(|c| c.is_ascii_alphabetic() || matches!(c, '_' | '-'))
                        && (1..=12).contains(&ext.len())
                        && ext.chars().all(|c| c.is_ascii_alphanumeric())
                        && ext.chars().any(|c| c.is_ascii_alphabetic())
                });
                if hidden_file || ordinary_file {
                    push(tok);
                    continue;
                }
            }
        } else if file_like_component(tok)
            && tok
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.chars().any(|c| c.is_ascii_alphabetic()))
        {
            // A produced file is very often reported as a filename because
            // the worker already named the containing folder in the previous
            // sentence. Requiring a slash made `launch.mp4` disappear from the
            // card even though `./launch.mp4` was accepted. The alphabetic
            // extension guard keeps versions such as `release.2026` out.
            push(tok);
            continue;
        }
        if (7..=40).contains(&tok.len()) && tok.bytes().all(|c| c.is_ascii_hexdigit()) {
            push(tok);
        }
    }
    for caps in number_ref.captures_iter(text) {
        if let Some(reference) = caps.get(1) {
            push(reference.as_str());
        }
    }
    out
}

/// References in model-authored prose that are explicitly presented as
/// outputs. Generic activity text routinely names input files, peer-owned
/// dirty files, or a different card's commit; treating every path-like token
/// as produced is the ATE-39 misattribution class.
pub fn output_asset_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    const MARKERS: [&str; 8] = [
        "produced ",
        "created ",
        "artifact: ",
        "artifacts: ",
        "output: ",
        "outputs: ",
        "wrote ",
        "generated ",
    ];
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        for marker in MARKERS {
            let Some(i) = lower.find(marker) else {
                continue;
            };
            let tail = &line[i + marker.len()..];
            for reference in asset_refs(tail) {
                if seen.insert(reference.clone()) {
                    out.push(reference);
                }
            }
            break;
        }
    }
    out
}

/// True when `text` contains at least one produced-asset pointer. Deliberately
/// a projection of [`asset_refs`] so transition enforcement and card rendering
/// cannot grow two subtly different definitions of evidence.
pub fn has_asset_link(text: &str) -> bool {
    !asset_refs(text).is_empty()
}

pub fn default_gates_for(item_type_raw: &str, target: TaskStatus) -> Vec<String> {
    let ty = core_item_type(item_type_raw);
    let list: &[&str] = match (ty, target) {
        // Dormant types (tripwire/watch): honest gates for what they ARE.
        (ItemType::Tripwire | ItemType::Watch, TaskStatus::Doing) => &[
            "Trigger condition documented on the card",
            "Armed and monitoring",
        ],
        (ItemType::Tripwire | ItemType::Watch, TaskStatus::Review) => {
            &["Fired: evidence of the triggering event recorded"]
        }
        (ItemType::Tripwire | ItemType::Watch, TaskStatus::Done) => {
            &["Fired and handled, or deliberately stood down (which, and why, on the card)"]
        }
        (ItemType::Tripwire | ItemType::Watch, TaskStatus::Verified) => {
            &["Outcome confirmed (handled recurrence, or stand-down still correct)"]
        }
        // Code (and unknown-typed legacy rows): the global status defaults.
        (ItemType::Code, TaskStatus::Doing) => &[
            "Scope & acceptance criteria are clear",
            "No blocking dependency",
            "Has an owner",
        ],
        (ItemType::Code, TaskStatus::Review) => &[
            "Implemented and self-tested",
            "Diff / PR is up",
            "Ready for another set of eyes",
        ],
        (ItemType::Code, TaskStatus::Done) => &["Implemented and merged", "Tests / lint pass"],
        // AF-719: criteria 2/3 used to have no truthful path for a code card in
        // a repo/domain with no deployment concept at all (a local analysis
        // script, a one-shot data-repo fix) — unlike criterion 1, which already
        // had the "if not applicable, note why" escape. amux-server's own code
        // genuinely deploys to a running service, so the bar is unchanged for
        // it; the escape only matters for a code card where it is honestly
        // inapplicable, and noting why is not a weaker bar than asserting a
        // deployment that never happened.
        (ItemType::Code, TaskStatus::Verified) => &[
            "CI/CD green (if e2e infra is unavailable, note why — that is not a failure)",
            "Deployed to prod (if this card has no deployment target, note why)",
            "Confirmed working in prod (if this card has no deployment target, note why)",
            "Zero regressions",
        ],
        // Decision (AF-323): a card whose only output is an answer from the
        // person who owns the call. The non-code default below would ALMOST fit,
        // but its `done` bar ("what happened, and why it is closed") is silent on
        // the one thing that must be on the card — WHO decided, and WHAT they
        // chose. An unrecorded decider is how a settled question gets re-asked,
        // and re-asking is the cost this type exists to stop.
        //
        // `doing` deliberately does NOT ask for an owner in the code sense. The
        // owner of a decision is the person who will answer, not the lane holding
        // the card, and requiring "has an owner" of a lane that is waiting on
        // The owner asks it to assert something false.
        (ItemType::Decision, TaskStatus::Doing) => &[
            "The choice is stated as a question with its options",
            "Named the person whose call this is",
        ],
        (ItemType::Decision, TaskStatus::Review) => &[
            "Options and their trade-offs are written up",
            "Ready for the decider",
        ],
        (ItemType::Decision, TaskStatus::Done) => {
            &["The decision is recorded on the card: what was chosen, by whom, and when"]
        }
        (ItemType::Decision, TaskStatus::Verified) => {
            &["The decision has been acted on, and still holds"]
        }
        // Every other (non-code, non-dormant) type: the honest non-code bar.
        (_, TaskStatus::Doing) => &["Scope is clear", "Has an owner"],
        (_, TaskStatus::Review) => &["Findings written up", "Ready for another set of eyes"],
        (_, TaskStatus::Done) => {
            &["Outcome recorded in the item (what happened, and why it is closed)"]
        }
        (_, TaskStatus::Verified) => &["Outcome confirmed to still hold"],
        // No status outside doing/review/done/verified is gated by default.
        _ => &[],
    };
    list.iter().map(|s| s.to_string()).collect()
}

/// The gate actually enforced for `row` entering `target` — the full scoped
/// ladder (worker > group > global; see [`effective_gate_scoped`]), with the
/// worker's groups resolved from its CC_TAGS.
///
/// [`effective_gate`] remains for callers with no DB handle and is the ladder
/// minus every stored tier. They must not drift: this one delegates rather
/// than re-deriving, so a change to type defaults cannot land in one and not
/// the other.
pub fn effective_gate_configured(
    conn: &rusqlite::Connection,
    row: &IssueRow,
    target: TaskStatus,
) -> Vec<String> {
    let groups = row
        .session
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(crate::api::session_verbs::lane_groups)
        .unwrap_or_default();
    effective_gate_scoped(conn, row, target, &groups)
}

/// The full gate precedence, with the worker's groups passed in so tests can
/// exercise every tier hermetically (lane_groups reads env files under
/// AMUX_HOME, which parallel tests cannot safely fake).
///
/// Most specific first (RR-0051, the owner 2026-08-11: "worker takes priority
/// over all, followed by group, then global"):
///   1. the card's own `gate` override — one card, deliberately special;
///   2. WORKER: `session_gates` row for the card's session — this table was
///      written by the SPA's per-worker gate editor since AMUX-2599 and,
///      until today, read by NOTHING at enforcement time: a user could author
///      a worker gate, watch the UI display it, and have every transition
///      judged by a different one (ethos rule 6 — the claim without the
///      implementation);
///   3. GROUP: `session_gates` rows keyed `group:<name>` for each of the
///      worker's groups (CC_TAGS), unioned in sorted-group order when the
///      worker is in several — all its groups' bars apply, deterministically;
///   4. GLOBAL: the operator-authored column gate (`statuses.gate_custom`);
///   5. the type-aware defaults.
///
/// Every tier fails CLOSED to the next: an absent, empty, or malformed row
/// means "inherit", never "no gate" (an empty gate would silently open the
/// strictest transitions on the board — same rule as `configured_gate`).
pub fn effective_gate_scoped(
    conn: &rusqlite::Connection,
    row: &IssueRow,
    target: TaskStatus,
    groups: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    effective_gate_with_source(conn, row, target, groups).0
}

/// WHICH TIER PRODUCED THE GATE (AF-169).
///
/// The refusal body has always told operators "the gate is DERIVED from the
/// type — set its type", and that is true only when the TYPE DEFAULT is what
/// refused. For a card in a scope with a custom gate, retyping changes nothing
/// and the operator gets a retyped card and the same refusal. AF-168's reporter
/// retyped TSPIN-2053 code -> research, watched the done gate not re-derive, and
/// concluded the override was pinned per-card; the hint is what sent them there.
///
/// The precedence walk already knows which tier won — it returns the moment one
/// matches — so the source costs nothing to report and is returned alongside
/// rather than re-derived by a second walk. Two walks would be two spellings of
/// the precedence to keep in step, which is the duplication this file's own
/// `KNOWN_TYPES` comment warns about one type over.
///
/// It varies by TRANSITION, not just by scope: measured 2026-08-23,
/// `group:amux` pins only `verified`, `tailspin` only `done`, `amux-cloud`
/// both `review` and `verified`. So the same card can have a type-derived gate
/// at one transition and a scope-derived one at the next, and a hint keyed on
/// "does this scope have an override" would be wrong half the time.
pub fn effective_gate_with_source(
    conn: &rusqlite::Connection,
    row: &IssueRow,
    target: TaskStatus,
    groups: &std::collections::BTreeSet<String>,
) -> (Vec<String>, GateSource) {
    let t = effective_gate_trail(conn, row, target, groups);
    (t.criteria, t.source)
}

/// One tier of the gate precedence, recorded AS CONSULTED (AMUX-3607).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GateLayer {
    /// `card` | `worker` | `group` | `column` | `type_default`.
    pub layer: &'static str,
    /// Which worker, which group, which type — the identity of the scope that
    /// was asked, so a reader can go look at the same row.
    pub scope: Option<String>,
    /// `applied` | `outranked` | `silent` | `not_applicable`.
    ///
    /// `outranked` is the load-bearing one and the reason this type exists.
    /// Under the old early-returning walk it was UNOBSERVABLE: when the card
    /// override won, nothing ever asked the worker layer, so a layer that held
    /// a real gate and a layer that held nothing were the same absence. An
    /// authorisation trail that cannot say "this rule existed and lost" answers
    /// "what applied" but not "why was this allowed", which is the question.
    pub verdict: &'static str,
    /// What this layer WOULD have imposed. Present on `outranked` too, because
    /// the rejected rule is the content of the answer, not context for it.
    pub criteria: Vec<String>,
}

/// The whole precedence walk, with every tier's verdict.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GateTrail {
    pub criteria: Vec<String>,
    #[serde(skip)]
    pub source: GateSource,
    /// Highest precedence first, always all five tiers.
    pub layers: Vec<GateLayer>,
}

impl GateTrail {
    /// The trail as ONE line for `issues.log` (AMUX-3607).
    ///
    /// Goes on the card's own append-only history rather than into a new store,
    /// deliberately. That log is where the transition is already recorded, it is
    /// not reaped, `/api/why` already reads it, and the History tab already
    /// renders it — so the authorisation record lands where someone asking "why
    /// was this allowed" is already looking, instead of in a table they would
    /// have to know to open. Ethos rule 4's second layer: a tag in a store the
    /// reader never opens is the same failure as no tag.
    ///
    /// Compact and greppable on purpose. `grep 'authz:' ` finds every
    /// authorisation decision on a card; `grep 'outranked'` finds every one
    /// where a rule existed and lost, which is the question the winning layer
    /// alone cannot answer.
    ///
    /// The count is the number of criteria that tier held, so a reader can tell
    /// an outranked tier with a real bar from one with a trivial one without
    /// the line carrying every criterion string.
    pub fn log_line(&self) -> String {
        let parts: Vec<String> = self
            .layers
            .iter()
            .map(|l| {
                let name = match (&l.scope, l.layer) {
                    // The card tier's scope is the card's own id, which the log
                    // line already lives on — repeating it is noise.
                    (_, "card") | (_, "column") | (None, _) => l.layer.to_string(),
                    (Some(s), "type_default") => format!("type:{s}"),
                    (Some(s), n) => format!("{n}:{s}"),
                };
                match l.verdict {
                    "silent" => format!("{name}=silent"),
                    "not_applicable" => format!("{name}=n/a"),
                    v => format!("{name}={v}({})", l.criteria.len()),
                }
            })
            .collect();
        format!("authz: {}", parts.join(" "))
    }
}

/// THE precedence walk. `effective_gate_with_source` is a projection of this,
/// deliberately, so there is one implementation and not two spellings to keep in
/// step (the duplication this file's own `KNOWN_TYPES` comment warns about, and
/// the shape ethos rule 1's corollary names: a view that re-derives its
/// predicate instead of sharing it drifts the moment either side changes).
///
/// It no longer early-returns. That costs, measured 2026-08-24 before writing
/// it rather than after: `session_gates` holds 4 rows behind a PK autoindex on
/// (session, status) and `statuses` holds 7, so consulting every tier is a
/// handful of trivial indexed probes. The early return was saving nothing worth
/// the blindness it caused.
pub fn effective_gate_trail(
    conn: &rusqlite::Connection,
    row: &IssueRow,
    target: TaskStatus,
    groups: &std::collections::BTreeSet<String>,
) -> GateTrail {
    let session = row.session.as_deref().filter(|s| !s.is_empty());

    // Consult everything FIRST, decide after. Interleaving the two is what made
    // "consulted and empty" and "never asked" indistinguishable.
    let card = row.gate_criteria();
    let worker_raw = session.and_then(|s| scoped_gate(conn, s, target));
    let worker_additive = worker_raw.as_ref().map(|(_, a)| *a).unwrap_or(false);
    let worker = worker_raw.map(|(c, _)| c);
    let mut group_merged: Vec<String> = Vec::new();
    let mut group_hits: Vec<String> = Vec::new();
    let mut group_additive = false;
    if session.is_some() {
        for group in groups {
            if let Some((list, additive)) = scoped_gate(conn, &format!("group:{group}"), target) {
                group_hits.push(group.clone());
                // ANY contributing group asking to be additive makes the merged
                // group tier additive. Union across groups is already this
                // function's rule for criteria, and a mixed answer has no
                // meaning: the merged list is one tier, so it either defers to
                // the type or replaces it.
                group_additive = group_additive || additive;
                for c in list {
                    if !group_merged.contains(&c) {
                        group_merged.push(c);
                    }
                }
            }
        }
    }
    let column_raw = configured_gate(conn, target);
    let column_additive = column_raw.as_ref().map(|(_, a)| *a).unwrap_or(false);
    let column = column_raw.map(|(c, _)| c);
    // `default_gates_for`, NOT `effective_gate`: the latter returns the CARD
    // OVERRIDE when one exists, so using it here made the type tier report the
    // card's criteria as its own — a tier claiming a rule it does not hold, in
    // the one record meant to say which rule came from where. Caught by
    // asserting the audit line as a whole string; a substring check would have
    // passed. Equivalent for the WINNER, which reaches this tier only when the
    // override is empty and the two agree by definition.
    let type_default = default_gates_for(&row.item_type, target);

    // AF-570: an ADDITIVE winning tier keeps the type default instead of
    // replacing it. Type first, so the card's own definition of finished leads
    // and the scope's process criteria follow. Deduped, because a scope is
    // allowed to restate a criterion the type already has and nobody should be
    // asked to acknowledge it twice.
    let union_with_type = |scope_criteria: Vec<String>| -> Vec<String> {
        let mut out = type_default.clone();
        for c in scope_criteria {
            if !out.contains(&c) {
                out.push(c);
            }
        }
        out
    };
    let (criteria, source, winner) = if !card.is_empty() {
        (card.clone(), GateSource::Card, "card")
    } else if let Some(g) = worker.clone() {
        let g = if worker_additive {
            union_with_type(g)
        } else {
            g
        };
        (
            g,
            GateSource::Worker(session.unwrap_or("").to_string()),
            "worker",
        )
    } else if !group_merged.is_empty() {
        let g = if group_additive {
            union_with_type(group_merged.clone())
        } else {
            group_merged.clone()
        };
        (
            g,
            GateSource::Group(groups.iter().cloned().collect::<Vec<_>>().join(", ")),
            "group",
        )
    } else if let Some(c) = column.clone() {
        let c = if column_additive {
            union_with_type(c)
        } else {
            c
        };
        (c, GateSource::Column, "column")
    } else {
        (
            type_default.clone(),
            GateSource::TypeDefault,
            "type_default",
        )
    };

    // `held` = this tier actually had a rule. A tier that held one and did not
    // win was OUTRANKED; one that held nothing was SILENT and could never have
    // applied. Same row count, opposite meanings.
    let layer =
        |name: &'static str, scope: Option<String>, held: Option<Vec<String>>| -> GateLayer {
            let (verdict, criteria) = match held {
                _ if name == winner => ("applied", criteria.clone()),
                Some(c) => ("outranked", c),
                None => ("silent", vec![]),
            };
            GateLayer {
                layer: name,
                scope,
                verdict,
                criteria,
            }
        };

    let layers = vec![
        layer(
            "card",
            Some(row.id.clone()),
            (!card.is_empty()).then_some(card),
        ),
        // A card with no session has no worker or group tier to consult at all.
        // Reporting that as `silent` would claim an empty answer from a scope
        // nobody asked, which is the same over-claim one layer along.
        match session {
            Some(s) => layer("worker", Some(s.to_string()), worker),
            None => GateLayer {
                layer: "worker",
                scope: None,
                verdict: "not_applicable",
                criteria: vec![],
            },
        },
        match session {
            Some(_) => layer(
                "group",
                (!group_hits.is_empty()).then(|| group_hits.join(", ")),
                (!group_merged.is_empty()).then_some(group_merged),
            ),
            None => GateLayer {
                layer: "group",
                scope: None,
                verdict: "not_applicable",
                criteria: vec![],
            },
        },
        layer("column", None, column),
        layer(
            "type_default",
            Some(row.item_type.clone()),
            Some(type_default),
        ),
    ];

    GateTrail {
        criteria,
        source,
        layers,
    }
}

/// Which tier of the precedence produced a card's gate for one transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateSource {
    /// The card's own `gate` column — one card, deliberately special.
    Card,
    /// A `session_gates` row for the card's own worker.
    Worker(String),
    /// One or more `group:<name>` rows, unioned.
    Group(String),
    /// The operator-authored column gate (`statuses.gate_custom`).
    Column,
    /// The item type's default — the ONLY tier retyping can change.
    TypeDefault,
}

impl GateSource {
    /// Can the operator change this gate by retyping the card? Only the type
    /// default derives from the type; every other tier ignores it, which is
    /// exactly what makes the `wrong_type?` hint false elsewhere.
    pub fn retype_would_help(&self) -> bool {
        matches!(self, GateSource::TypeDefault)
    }

    /// The tier as a stable token, for a CLIENT that must branch on it rather
    /// than show it (AMUX-3573).
    ///
    /// `explain()` below is prose and it is the right thing for a refusal body,
    /// but the SPA needs to decide whether to render a badge and which one, and
    /// the only alternatives to a token are parsing that sentence or inferring
    /// from `retype_would_help` — which cannot separate Worker from Group from
    /// Column, the three tiers a human most needs told apart. Kept short and
    /// lowercase because it is an identifier, not a label.
    pub fn token(&self) -> &'static str {
        match self {
            GateSource::Card => "card",
            GateSource::Worker(_) => "worker",
            GateSource::Group(_) => "group",
            GateSource::Column => "column",
            GateSource::TypeDefault => "type",
        }
    }

    /// The named scope the gate came from (`amux`, `group:amux`, …), or empty
    /// for tiers that have no scope to name. Separate from `token` so a client
    /// can render "group amux" without string-splitting the token.
    pub fn scope(&self) -> String {
        match self {
            GateSource::Worker(w) => w.clone(),
            GateSource::Group(g) => g.clone(),
            GateSource::Card | GateSource::Column | GateSource::TypeDefault => String::new(),
        }
    }

    /// A sentence for the refusal body, so the operator learns WHERE the bar
    /// came from instead of being sent to change something irrelevant.
    pub fn explain(&self) -> String {
        match self {
            GateSource::Card => "this card carries its own `gate` override, so the type is \
                 not what refused; edit the card's gate or ack it honestly"
                .to_string(),
            GateSource::Worker(w) => format!(
                "this gate comes from the `{w}` WORKER scope, not from the item type — \
                 retyping will NOT change it. See GET /api/board/session-gates."
            ),
            GateSource::Group(g) => format!(
                "this gate comes from the GROUP scope ({g}), not from the item type — \
                 retyping will NOT change it. See GET /api/board/session-gates."
            ),
            GateSource::Column => "this gate comes from the operator-authored COLUMN gate, \
                 not from the item type — retyping will NOT change it"
                .to_string(),
            GateSource::TypeDefault => "this gate is the item TYPE's default, so correcting \
                 the type is the honest fix if the type is wrong"
                .to_string(),
        }
    }
}

/// One scope's gate row from `session_gates` (scope key is a session name or
/// `group:<name>`), or None when the row is absent, empty, or unreadable —
/// every "cannot tell" inherits the next tier rather than opening the gate.
/// The marker a scoped gate uses to declare itself ADDITIVE (AF-570).
///
/// A scoped gate normally REPLACES every tier below it, which is what makes the
/// precedence readable. That is wrong for a gate whose criteria are about HOW a
/// card was checked rather than WHAT it is: group:amux wants "a different worker
/// reviewed it, and checked rather than believed" to apply to every card, while
/// still letting each item TYPE say what being finished means for it. Under
/// replacement those two cannot both be true, so setting the group gate to the
/// peer criteria alone silently removes "Confirmed working in prod" from every
/// `code` card (found by amux-cloud, reading effective_gate_trail, before this
/// was built rather than after it shipped).
pub const GATE_ADDITIVE_MARKER: &str = "@additive";

/// An operator-authored gate for a scope, plus whether it is ADDITIVE.
///
/// OPT-IN, so this is a no-op for every gate that does not carry the marker: the
/// fleet's other groups resolve through this same function and were not part of
/// the decision to change amux's gate.
fn scoped_gate(
    conn: &rusqlite::Connection,
    scope: &str,
    target: TaskStatus,
) -> Option<(Vec<String>, bool)> {
    let id = status_to_db(target, "");
    let gate: Option<String> = conn
        .query_row(
            "SELECT gate FROM session_gates WHERE session = ?1 AND status = ?2",
            rusqlite::params![scope, id],
            |r| r.get(0),
        )
        .ok()?;
    let list: Vec<String> = serde_json::from_str(&gate?).ok()?;
    let mut additive = false;
    let list: Vec<String> = list
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .filter(|s| {
            if s.eq_ignore_ascii_case(GATE_ADDITIVE_MARKER) {
                additive = true;
                false // the marker is a directive, never a criterion to acknowledge
            } else {
                true
            }
        })
        .collect();
    // A gate of ONLY the marker holds no criteria, so it is not a rule and must
    // not win its tier. Returning it would hand the winner an empty criteria
    // list, which reads as "no gate" and opens the strictest transitions -- the
    // same failure `configured_gate` documents one function down.
    (!list.is_empty()).then_some((list, additive))
}

/// The operator-authored gate for a column, plus whether it is ADDITIVE
/// (AF-393), or None.
///
/// Returns None for a seeded row, an empty list, or unreadable JSON — every
/// "cannot tell" answer falls back to the type defaults rather than to an empty
/// gate. An empty gate would mean NO gate, so a malformed row must never read as
/// permission (it would silently open the strictest transitions on the board).
///
/// Mirrors [`scoped_gate`] exactly (same marker, same empty-after-marker
/// fallthrough) so the column tier can opt into the same union-with-type-default
/// behaviour the worker and group tiers already have — AF-393 found this tier
/// was the one place a fleet-wide gate could only REPLACE each type's own
/// criteria, never add to them.
pub fn configured_gate(
    conn: &rusqlite::Connection,
    target: TaskStatus,
) -> Option<(Vec<String>, bool)> {
    let id = status_to_db(target, "");
    let (gate, custom): (Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT gate, gate_custom FROM statuses WHERE id = ?1",
            rusqlite::params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    if custom.unwrap_or(0) != 1 {
        return None;
    }
    let list: Vec<String> = serde_json::from_str(&gate?).ok()?;
    let mut additive = false;
    let list: Vec<String> = list
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .filter(|s| {
            if s.eq_ignore_ascii_case(GATE_ADDITIVE_MARKER) {
                additive = true;
                false // the marker is a directive, never a criterion to acknowledge
            } else {
                true
            }
        })
        .collect();
    (!list.is_empty()).then_some((list, additive))
}

pub fn effective_gate(row: &IssueRow, target: TaskStatus) -> Vec<String> {
    let over = row.gate_criteria();
    if !over.is_empty() {
        return over;
    }
    default_gates_for(&row.item_type, target)
}

/// Wrap criterion strings into a core [`Gate`] guarding `target`, so
/// [`board::apply_transition`] / [`board::why_blocked`] enforce and explain
/// them through the one shared code path. Criteria verify as `ModelJudgment`
/// (an acknowledgement IS a judgment call, recorded as `ModelTranscript`
/// evidence when the caller acks honestly) — the free verifier kinds land
/// when gates become first-class stored entities (RR-0051/Invariant 18).
pub fn core_gates(criteria: &[String], target: TaskStatus) -> Vec<Gate> {
    if criteria.is_empty() {
        return Vec::new();
    }
    vec![Gate {
        id: gate_id_for(target),
        scope: amux_core::scope::Scope::Global,
        guards: target,
        applies_to_types: None,
        criteria: criteria
            .iter()
            .map(|c| GateCriterion {
                description: c.clone(),
                verifier: VerifierKind::ModelJudgment { prompt: c.clone() },
                required: true,
            })
            .collect(),
    }]
}

// ---------------------------------------------------------------------------
// Log convention
// ---------------------------------------------------------------------------

/// A `` `YYYY-MM-DD` `` line on its own, distinct from an ordinary
/// `` `HH:MM` message `` entry by length and shape alone. Returns the date
/// text when `line` is exactly that.
fn date_separator(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix('`')?.strip_suffix('`')?;
    let b = inner.as_bytes();
    (b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && inner[..4].bytes().all(|c| c.is_ascii_digit())
        && inner[5..7].bytes().all(|c| c.is_ascii_digit())
        && inner[8..10].bytes().all(|c| c.is_ascii_digit()))
    .then_some(inner)
}

/// Append one history line exactly the way Python's `_append_board_log`
/// did: `` (log.rstrip() + "\n`HH:MM` " + line).strip() `` — so logs written
/// by either server interleave without corrupting each other's lines.
///
/// AF-470: `HH:MM` alone lost the date, so a multi-day log's time axis had
/// to be INFERRED from where the clock visibly wraps backwards (measured on
/// TG-3239's 74 entries) rather than read. Every option that stamped every
/// line paid a per-line width cost this view's own mobile rules (375px)
/// don't have room for; the owner's call (2026-09-18) was a date only where the
/// day actually changes: `` `YYYY-MM-DD` `` as its own line, inserted the
/// first time an entry lands on a day the log hasn't seen a separator for
/// yet. A log with no separator at all (every entry written before this
/// existed) gets one on its very next append — that is the honest
/// boundary: existing HH:MM-only entries are baked in and stay ambiguous
/// forever, which is the same limit the card's own options all shared.
pub fn append_log(existing: Option<&str>, hhmm: &str, line: &str) -> String {
    let base = existing.unwrap_or("").trim_end();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let last_separator = base.lines().rev().find_map(date_separator);
    let mut out = base.to_string();
    if last_separator != Some(today.as_str()) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push('`');
        out.push_str(&today);
        out.push('`');
    }
    format!("{out}\n`{hhmm}` {line}").trim().to_string()
}

// ---------------------------------------------------------------------------
// Owner notes on an open ask (gs12 review finding 2, MG-2017)
// ---------------------------------------------------------------------------

/// Opens the card-log line that carries an owner-side note added while the card
/// waits in `needsyou`. The rest of the log summarises desc edits as `desc +N
/// chars`; these notes are copied because an answer to the ask must carry them.
///
/// MG-2017, 2026-10-10: the owner's condition ("3eed662 must never delete
/// Tailspin") sat in the card's desc, written by the Chat tab, and the
/// approval clicked later reached the worker as a bare "Approved (MG-2017):
/// ... Proceed." The worker landed the DSAR executor without the exclusion
/// (274a2ec1e96). The desc could not say which lines were the owner's, so
/// nothing could put them beside the approval.
pub const ASK_NOTE_TAG: &str = "owner note on the open ask, by ";
/// A note longer than this is clipped in the log line, and the line says so.
pub const ASK_NOTE_MAX_CHARS: usize = 1200;

/// The log line for one owner-side note. One line: newlines become ` / `.
pub fn ask_note_log_line(who: &str, note: &str) -> String {
    let flat = note.split_whitespace().collect::<Vec<_>>().join(" ");
    let n = flat.chars().count();
    let body: String = flat.chars().take(ASK_NOTE_MAX_CHARS).collect();
    let more = if n > ASK_NOTE_MAX_CHARS {
        format!(" [clipped at {ASK_NOTE_MAX_CHARS} of {n} chars; the full note is in the card desc]")
    } else {
        String::new()
    };
    format!("{ASK_NOTE_TAG}{who}: {body}{more}")
}

/// Every owner-side note recorded since the card last entered `needsyou`, in
/// order, each as `"<who>: <text>"`. A card filed straight into `needsyou` has
/// no entry line, so every note in its log counts.
pub fn owner_notes_since_ask(log: &str) -> Vec<String> {
    static ENTERED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"->\s*needsyou\b").expect("constant needsyou entry regex")
    });
    let mut out = Vec::new();
    for line in log.lines() {
        // `HH:MM` stamp, then the entry text.
        let entry = line
            .trim()
            .strip_prefix('`')
            .and_then(|r| r.split_once("` "))
            .map(|(_, rest)| rest)
            .unwrap_or("");
        if let Some(note) = entry.strip_prefix(ASK_NOTE_TAG) {
            out.push(note.trim().to_string());
        } else if ENTERED.is_match(entry) {
            out.clear();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// AF-510: fleet-wide needs:you digest producer
// ---------------------------------------------------------------------------

/// One row of the fleet-wide needs:you digest -- what would be shown to the
/// owner, regardless of which channel eventually carries it there.
pub struct NeedsYouDigestCard {
    pub id: String,
    pub session: String,
    pub title: String,
    pub ask_question: Option<String>,
    pub ask_actor: Option<String>,
    pub archived: bool,
    pub asked_at: f64,
    pub age_days: f64,
}

/// AF-510. Fleet-wide needs:you digest: every non-terminal card that is
/// waiting on a human, aged by the SAME clock `board_drive.rs`'s per-lane
/// renag uses -- `MIN(issue_tags.added_at)` for a tagged ask, falling back to
/// `i.updated` only when no tag row exists (AC-178: `updated` alone is
/// last-touch, so the most-commented asks would look youngest) -- so a
/// fleet-wide view and the per-lane renag never disagree about how old the
/// same ask is.
///
/// Returns the OLDEST `cap` cards fleet-wide, plus the TRUE total before
/// capping. Age is the ordering signal on purpose (AF-510's own
/// recommendation: a week-old queue is what costs the owner, not today's
/// newest asks), and the true total travels separately so a digest can never
/// repeat the 92-cards-in-one-SMS mistake (autofix.rs's own comment on why
/// broadcasts get capped) while still saying what it could not show (ethos
/// rule 4 -- a capped list that does not report its own population reads as
/// complete).
///
/// Caller decides delivery; this function decides nothing about a channel.
pub fn needsyou_digest(
    conn: &Connection,
    now: f64,
    cap: usize,
) -> rusqlite::Result<(Vec<NeedsYouDigestCard>, usize)> {
    let mut all: Vec<NeedsYouDigestCard> = conn
        .prepare(
            "SELECT i.id, i.session, i.title, i.ask_question, i.ask_actor, \
                    COALESCE(i.archived,0), COALESCE(MIN(t.added_at), i.updated) AS asked_at \
             FROM issues i LEFT JOIN issue_tags t \
                  ON t.issue_id = i.id AND lower(t.tag) LIKE 'needs:you%' \
             WHERE i.deleted IS NULL AND i.owner_type='agent' \
             AND (t.tag IS NOT NULL OR i.status='needsyou') \
             AND i.status NOT IN ('done','verified','discarded') \
             GROUP BY i.id HAVING asked_at IS NOT NULL \
             ORDER BY asked_at ASC",
        )?
        .query_map([], |r| {
            let asked_at: f64 = r.get(6)?;
            Ok(NeedsYouDigestCard {
                id: r.get(0)?,
                session: r.get(1)?,
                title: r.get(2)?,
                ask_question: r.get(3)?,
                ask_actor: r.get(4)?,
                archived: r.get::<_, i64>(5)? != 0,
                asked_at,
                age_days: (now - asked_at) / 86400.0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let total = all.len();
    all.truncate(cap);
    Ok((all, total))
}

// ---------------------------------------------------------------------------
// Id minting (shared issue_counters table)
// ---------------------------------------------------------------------------

/// Replicates Python `_prefix_from_session`: 'my-project' -> "MP",
/// single-word 'orch' -> "ORCH", empty -> "AMUX". Both servers must derive
/// the identical prefix or the shared counters stop preventing collisions.
pub fn prefix_from_session(session: &str) -> String {
    let words: Vec<&str> = session
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect();
    let clean = |s: String| -> String {
        s.chars()
            .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            .take(5)
            .collect()
    };
    let raw = match words.len() {
        0 => return "AMUX".into(),
        1 => clean(words[0].to_uppercase()),
        _ => clean(
            words
                .iter()
                .filter_map(|w| w.chars().next())
                .collect::<String>()
                .to_uppercase(),
        ),
    };
    if raw.is_empty() {
        "AMUX".into()
    } else {
        raw
    }
}

/// Replicates Python `_next_issue_id` byte-for-byte against the SAME
/// `issue_counters` rows: seed the prefix at 1, post-increment, return
/// `<prefix>-<n>`. Because both servers use this one shared counter, ids
/// minted by either can never collide.
pub fn next_issue_id(conn: &Connection, prefix: &str) -> rusqlite::Result<String> {
    conn.execute(
        "INSERT OR IGNORE INTO issue_counters (prefix, next_n) VALUES (?1, 1)",
        params![prefix],
    )?;
    let n: i64 = conn.query_row(
        "UPDATE issue_counters SET next_n = next_n + 1 WHERE prefix = ?1 RETURNING next_n - 1",
        params![prefix],
        |r| r.get(0),
    )?;
    Ok(format!("{prefix}-{n}"))
}

// ---------------------------------------------------------------------------
// Row struct + queries
// ---------------------------------------------------------------------------

/// One live `issues` row, Python column shapes preserved: raw status/type
/// strings, unix-second ints, JSON-array TEXT columns decoded to vecs.
///
/// `Default` is derived so a test can name the ONE field it cares about and
/// leave the other twenty-five alone. A test that has to spell out an entire row
/// to check one property is a test that stops being written.
#[derive(Debug, Clone, Default)]
pub struct IssueRow {
    /// The semantic id ("AMUX-123") — the wire identity. See [`internal_id`].
    pub id: String,
    pub title: String,
    pub desc: String,
    /// RAW status spelling as stored (e.g. `needsyou`). Parse via
    /// [`parse_status`]; write via [`status_to_db`].
    pub status: String,
    /// Owner worker NAME (the Python board speaks names, not WorkerIds).
    pub session: Option<String>,
    pub creator: String,
    pub due: Option<String>,
    /// Unix seconds (INTEGER in the live schema).
    pub created: i64,
    /// Unix seconds.
    pub updated: i64,
    pub owner_type: String,
    pub due_time: Option<String>,
    pub pinned: i64,
    pub gcal_event_id: Option<String>,
    pub pos: f64,
    pub notified: i64,
    /// Card-level gate override: JSON array TEXT, or NULL.
    pub gate: Option<String>,
    pub shepherd: Option<String>,
    /// RAW type string — legacy values are exposed as-is; [`core_item_type`]
    /// maps them for gate/state-machine purposes only.
    pub item_type: String,
    pub archived: i64,
    /// Decoded from the JSON-array TEXT column (semantic ids).
    pub depends_on: Vec<String>,
    pub reviewer: Option<String>,
    /// The epic this card rolls up under: the semantic id of a type=epic card,
    /// or NULL (AMUX-2992). Not a foreign key — a dangling id reads as no-epic.
    pub epic: Option<String>,
    /// When this card entered a TERMINAL status (done/verified/discarded), unix
    /// seconds; cleared when it leaves one (AMUX-3609).
    ///
    /// NULL means NOT RECORDED, never "not closed". Most of the board predates
    /// the column and its journal rows were reaped at 14 days, so a consumer
    /// that reads NULL as still-open will be wrong about almost every card.
    /// Filter on `closed_at IS NOT NULL` when you need a date; `IS NULL` means
    /// nothing.
    pub closed_at: Option<i64>,
    /// Append-only history (see [`append_log`]); NULL until first line.
    pub log: Option<String>,
    /// The Python optimistic-concurrency counter (`expect_rev` checks this).
    pub rev: i64,
    pub source_ref: Option<String>,
    /// What was actually RUN or produced to close this card (AF-321): a
    /// command, a URL exercised, a screenshot path, a commit sha.
    ///
    /// Its own column on purpose. `done_requires_asset_link` looks for a
    /// path/sha/URL-shaped token anywhere in `desc`, which the card's own
    /// PROBLEM STATEMENT supplies: measured 2026-08-29, 843 of 1372 open cards
    /// (61%) satisfied that gate on their filed text with no work done. A field
    /// nobody has written yet cannot be filled by the statement of the problem,
    /// which is the whole property this column buys.
    ///
    /// NULL means NOT RECORDED, never "no evidence exists" — most of the board
    /// predates the column. The honest "there is no artifact" answer is the
    /// text `none: <reason>`, which is stored, countable, and deliberately NOT
    /// the same as NULL.
    pub evidence: Option<String>,
    /// Which of [`ASK_TYPES`] this card is waiting on (AF-318).
    ///
    /// NULL means NOT RECORDED, never "no ask exists" — the 445 cards that
    /// predate the column are all NULL, and a sweep that reads NULL as
    /// "untyped, therefore junk" would discard real asks along with the rest.
    /// The gate applies to the TRANSITION, so history is left as it is and the
    /// backlog is drained by re-asking, not by a migration guessing.
    pub ask_type: Option<String>,
    /// One sentence: what is being asked.
    pub ask_question: Option<String>,
    /// One sentence: what ends the block. The half that makes an ask
    /// falsifiable — without it nobody but the author can tell whether an
    /// answer landed.
    pub ask_unblocks: Option<String>,
    /// Specific person or external actor whose response is required. Generic
    /// values such as "human" are refused by the needsyou gate.
    pub ask_actor: Option<String>,
    /// The continuation contract (AMUX-3946). `next_action` is what the next
    /// actor should DO and is the only one gated; `last_result` is what the
    /// previous attempt produced; `unresolved` is what is still open.
    ///
    /// `unresolved` is deliberately ungated: requiring it would make every card
    /// invent an open question to be claimable, and a manufactured question is
    /// worse than none because it reads as a real one.
    /// When the card entered its CURRENT status (AMUX-3947). `None` means the
    /// card predates migration 0040 and has not moved since: not measured, and
    /// consumers must render it that way rather than as zero.
    pub entered_state_at: Option<i64>,
    /// WHERE the card came from, as a KIND: `agent` for a real create through the
    /// API, `capture` for an auto-captured human prompt, and the name of the job
    /// for a card a runtime loop filed. NULL means the row predates the field
    /// (AF-367) and is NOT a claim about which population it belonged to.
    pub source: Option<String>,
    /// What this card is waiting for, orthogonal to `status` (AMUX-3949). NULL
    /// means not blocked. A card keeps its lifecycle POSITION and separately
    /// says it is stuck, which `status='blocked'` could not express.
    ///
    /// The legacy `blocked` status is grandfathered and still in use by 66 cards
    /// belonging to other lanes, so every consumer must honour BOTH spellings.
    pub blocked_on: Option<String>,
    pub next_action: Option<String>,
    pub last_result: Option<String>,
    pub unresolved: Option<String>,
    pub last_verified_at: Option<i64>,
    /// Rust per-row version (migration 0002). Bumped alongside `rev`.
    pub version: i64,
    pub tags: Vec<String>,
    /// JSON array of measurable acceptance criteria (migration 0045).
    /// NULL means not specified, not "no criteria exist".
    pub acceptance_criteria: Option<String>,
    /// Structured decision fields (migration 0045). Only meaningful when
    /// `item_type == "decision"`.
    pub decision_question: Option<String>,
    pub decision_rationale: Option<String>,
    /// Semantic id of the decision this one supersedes.
    pub decision_supersedes: Option<String>,
    /// Structured wait, orthogonal to status (migration 0048). JSON object:
    /// `{"actor":"human","type":"judgment","question":"...","unblocks":"..."}`.
    /// NULL means not waiting on anyone specific. A card keeps its lifecycle
    /// position and separately declares who it is waiting on.
    pub waiting_on: Option<String>,
    /// Server-verified worker that created this card for a different worker.
    /// This is board state, not provider conversation context.
    pub requested_by: Option<String>,
    /// Optional worker to notify after the card first enters a terminal state.
    /// For peer requests the API constrains this to `requested_by`.
    pub callback_session: Option<String>,
    /// Optional instruction appended to the factual terminal notification.
    pub callback_prompt: Option<String>,
    /// `armed` -> `pending` -> `dispatching` -> `queued`, or `refused`.
    pub callback_state: Option<String>,
    /// Stable steering id used to make crash recovery idempotent.
    pub callback_message_id: Option<String>,
    /// Unix seconds when callback delivery was durably queued.
    pub callback_fired_at: Option<i64>,
    /// Visible refusal/recovery detail; never hidden in logs alone.
    pub callback_error: Option<String>,
    /// Hard lease (RR-0052, migration 0068). `lease_owner` is the lane NAME
    /// holding this card; NULL means no lease (every legacy card), which behaves
    /// exactly as before. The timestamps are unix seconds; `lease_generation` is
    /// bumped on every reclaim so a write from a dead claimant is recognizable.
    pub lease_owner: Option<String>,
    pub lease_acquired_at: Option<i64>,
    pub lease_heartbeat_at: Option<i64>,
    pub lease_expires_at: Option<i64>,
    pub lease_generation: i64,
    /// Set ONLY when `desc` holds a bounded PREFIX rather than the whole
    /// string, which the slim list does to stop hydrating ~30 MB of prose per
    /// call (AF-346). `None` means `desc` is complete and every consumer
    /// behaves exactly as it did before this field existed.
    ///
    /// It carries the two derivations that cannot be recomputed from a prefix.
    /// The other three can: `desc_head` is the first non-empty line (verified
    /// identical from a 512-char prefix on 8,260 live cards), `log_n` reads
    /// `log`, which is still whole, and `needsyou_note` needs prose only for
    /// rows that carry a marker, which are hydrated in full.
    pub desc_prefixed: Option<DescPrefixed>,
}

/// What a truncated `desc` cannot answer for itself (AF-346).
///
/// Both come from SQL beside the prefix. They are NOT recomputable in Rust from
/// what was hydrated, which is exactly why they are carried rather than derived
/// a second time: a fallback that silently computed them from the prefix would
/// return a smaller number that looks like a real one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescPrefixed {
    /// `desc.chars().count()` over the WHOLE string.
    pub desc_len: usize,
    /// `"New task:"` occurrences across the whole `desc` AND `log`.
    pub folded_n: usize,
}

impl IssueRow {
    /// The card-level gate override as a criterion list ([] when unset).
    pub fn gate_criteria(&self) -> Vec<String> {
        match &self.gate {
            None => Vec::new(),
            Some(s) => serde_json::from_str::<Vec<serde_json::Value>>(s)
                .map(|v| {
                    v.into_iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// RR-0111a: the canonical replay snapshot of this row — also the API's
    /// detail body (`api::board::detail_body` delegates here). ONE function
    /// serializes the row at event-write time and at verify time, so
    /// `db::replay::verify_replay`'s comparison cannot drift from what the
    /// journal recorded.
    ///
    /// `tags` are SORTED: the live read assembles them via `GROUP_CONCAT`,
    /// whose order SQLite does not define, while an event snapshot carries
    /// the caller's staging order — without one canonical order, replay
    /// verification would report phantom tag divergences on identical sets.
    pub fn snapshot(&self) -> serde_json::Value {
        self.snapshot_fields(true)
    }

    /// The one serializer behind [`snapshot`](Self::snapshot) (prose included:
    /// replay/journal/detail contract, unchanged) and
    /// [`snapshot_slim`](Self::snapshot_slim) (prose never allocated). Map
    /// equality in serde_json is key-set equality, so the split cannot change
    /// what replay verification compares.
    fn snapshot_fields(&self, with_prose: bool) -> serde_json::Value {
        let mut tags = self.tags.clone();
        tags.sort();
        let mut v = serde_json::json!({
            "id": self.id,
            "title": self.title,
            "status": self.status,
            "session": self.session,
            "shepherd": self.shepherd,
            "type": self.item_type,
            "creator": self.creator,
            // AF-367: WHERE the card came from, as a kind. `creator` cannot
            // answer it — the capture daemon and the amux LANE both stamp
            // "amux" there, 49 of 90 in one 24h window belonging to other
            // lanes. NULL on rows that predate the field, which means "unknown"
            // and not a claim about which population it was.
            "source": self.source,
            "due": self.due,
            "due_time": self.due_time,
            "created": self.created,
            "updated": self.updated,
            "owner_type": self.owner_type,
            "pinned": self.pinned,
            "pos": self.pos,
            "archived": self.archived,
            "depends_on": self.depends_on,
            "reviewer": self.reviewer,
            "epic": self.epic,
            "source_ref": self.source_ref,
            "last_verified_at": self.last_verified_at,
            // In BOTH snapshots, for the reason `closed_at` gives below: the
            // question this column exists to answer ("which done cards closed
            // without real evidence") is a LIST query, so withholding it from
            // the list body would ship the column and hide it from its only
            // caller.
            "evidence": self.evidence,
            // In BOTH snapshots for the same reason: "which needsyou cards
            // carry a real ask" is a LIST query, and the owner view ranks on it.
            "ask_type": self.ask_type,
            "ask_question": self.ask_question,
            "ask_unblocks": self.ask_unblocks,
            "ask_actor": self.ask_actor,
            "entered_state_at": self.entered_state_at,
            "blocked_on": self.blocked_on,
            "next_action": self.next_action,
            "last_result": self.last_result,
            "unresolved": self.unresolved,
            "acceptance_criteria": parse_json_or_raw_string(self.acceptance_criteria.as_deref()),
            "decision_question": self.decision_question,
            "decision_rationale": self.decision_rationale,
            "decision_supersedes": self.decision_supersedes,
            // AF-930: was `.and_then(|s| serde_json::from_str(s).ok())`, which
            // reports the same `null` for "empty" and "holds real content
            // that failed to parse" -- same defect `parse_json_or_raw_string`
            // exists to fix for `acceptance_criteria` (AF-711), unfixed here.
            // A pre-fix plain-string value (or one written by a client that
            // never JSON-encoded it) rendered as `null` with no sign anything
            // was wrong.
            "waiting_on": parse_json_or_raw_string(self.waiting_on.as_deref()),
            "requested_by": self.requested_by,
            "callback": self.callback_session.as_ref().map(|session| serde_json::json!({
                "session": session,
                "prompt": self.callback_prompt,
                "trigger": "dependency_resolution",
                // AF-681: this used to be called `resolution_status`, which reads
                // as "how did THIS card resolve" -- wingtip reported it reading
                // "verified" on a card that was actually `discarded`. It never
                // answered that question: it is `verified_is_meaningful(item_type)`,
                // a constant for the TYPE, computed the same way whether this card
                // discarded, verified, or never fired at all. `dependency_resolved`
                // right below is the real per-card answer. Renamed to say what it
                // actually is: which word THIS TYPE's completion is spelled with,
                // for phrasing a callback prompt before anything has happened yet.
                "completion_label_for_type": if amux_core::board::verified_is_meaningful(core_item_type(&self.item_type)) { "verified" } else { "done" },
                "dependency_resolved": dependency_is_resolved(&self.status, &self.item_type),
                "state": self.callback_state,
                "message_id": self.callback_message_id,
                "fired_at": self.callback_fired_at,
                "error": self.callback_error,
            })),
            // In BOTH snapshots deliberately, i.e. NOT in `slim_omits`. The
            // motivating question ("which cards closed in this window") is a
            // LIST query, so omitting it from the list body would ship the
            // column and withhold it from its only caller — the AF-161 shape,
            // twice already (`desc` at c207339, `reviewer` at AF-161).
            "closed_at": self.closed_at,
            "rev": self.rev,
            "gate": self.gate_criteria(),
            "tags": tags,
            "version": self.version,
        });
        if with_prose {
            let obj = v.as_object_mut().expect("snapshot_fields is an object");
            obj.insert("desc".into(), serde_json::json!(self.desc));
            obj.insert("log".into(), serde_json::json!(self.log));
        }
        v
    }

    /// [`snapshot`](Self::snapshot) without the prose columns (AMUX-3496).
    /// The slim list used to build the FULL snapshot per row — cloning desc
    /// and log, 6MB+ across a live list — and then delete both keys. This
    /// never allocates the prose at all. Both snapshots are the same
    /// [`snapshot_fields`](Self::snapshot_fields) call, so they cannot drift;
    /// `snapshot_slim_is_snapshot_minus_prose` pins it anyway.
    pub fn snapshot_slim(&self) -> serde_json::Value {
        self.snapshot_fields(false)
    }

    /// Bridge into the core [`Task`] so every status change runs through
    /// [`board::apply_transition`]. `None` when the stored status string is
    /// not in the shared vocabulary (a custom Python lane) — callers must
    /// refuse the transition honestly rather than guess.
    ///
    /// `worker` is the LEASE holder (`lease_owner`), not `session`: an owner
    /// NAME mapped to a `WorkerId` via `foreign_worker_id` so core's
    /// `AlreadyClaimed` becomes name-equality (RR-0052). A card with no lease is
    /// `None` and ungated, exactly as before. NO CARD MAY VANISH (AMUX-2632).
    ///
    /// This opened `parse_status(&self.status)?`, so a status outside the
    /// closed vocabulary returned None — and the orchestrator's one caller did
    /// `else { continue }`. A card in an operator-created column was therefore
    /// INVISIBLE to the orchestrator: not blocked, not waiting, not reported,
    /// simply absent, with no log line anywhere saying so.
    ///
    /// That was theoretical until `board.rs` gained its `unmodelled_status`
    /// branch, which lets a card MOVE INTO a custom column. It is now reachable
    /// by the documented path — `POST /api/board/statuses` then a move — and
    /// latent only because all eleven live statuses happen to parse.
    ///
    /// An unmodelled column maps to [`TaskStatus::Blocked`], which is exactly
    /// what it is: blocked on configuration the orchestrator cannot model. The
    /// ENUM STAYS CLOSED — `parse_status` still returns None, because "security
    /// review" is genuinely not a member of the shared vocabulary and teaching
    /// the parser to guess would make every consumer's match arm a lie. The
    /// mapping belongs here, at the boundary, where the raw string is still
    /// available to whoever needs to name the column.
    pub fn to_task(&self) -> Option<Task> {
        let status = parse_status(&self.status).unwrap_or(TaskStatus::Blocked);
        let creator = if self.creator.trim().is_empty() {
            Actor::System {
                component: "python-board".into(),
            }
        } else {
            Actor::Human {
                name: self.creator.clone(),
            }
        };
        Some(Task {
            id: internal_id(&self.id),
            title: self.title.clone(),
            desc: self.desc.clone(),
            status,
            // RR-0052: the holder is the lease owner (lane NAME), mapped to a
            // WorkerId via `foreign_worker_id` so core's `AlreadyClaimed` becomes
            // name-equality. NULL lease -> None -> ungated, exactly as before.
            worker: self
                .lease_owner
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(crate::orchestrator::runtime::foreign_worker_id),
            item_type: core_item_type(&self.item_type),
            creator,
            created_at: ts(self.created),
            updated_at: ts(self.updated),
            archived: self.archived != 0,
            pinned: self.pinned != 0,
            depends_on: self.depends_on.iter().map(|d| internal_id(d)).collect(),
            reviewer: self
                .reviewer
                .as_ref()
                .map(|n| Actor::Human { name: n.clone() }),
            gate_override: None,
            tags: self.tags.clone(),
            version: u64::try_from(self.version).unwrap_or(0),
        })
    }
}

fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap_or_else(Utc::now)
}

/// Shared column list so row indices cannot drift from the query text.
/// `desc` is quoted — it is an SQL keyword. `deleted` is never selected;
/// it is filtered in every WHERE instead (soft delete, Python semantics).
const COLS: &str = "i.id, i.title, i.\"desc\", i.status, i.session, i.creator, i.due, \
     i.created, i.updated, i.owner_type, i.due_time, COALESCE(i.pinned,0), \
     i.gcal_event_id, COALESCE(i.pos,0), COALESCE(i.notified,0), i.gate, i.shepherd, \
     i.type, COALESCE(i.archived,0), i.depends_on, i.reviewer, i.log, \
     COALESCE(i.rev,0), i.source_ref, i.last_verified_at, COALESCE(i.version,0), \
     i.epic, i.closed_at, GROUP_CONCAT(t.tag), i.evidence, \
     i.ask_type, i.ask_question, i.ask_unblocks, \
     i.next_action, i.last_result, i.unresolved, i.entered_state_at, i.blocked_on, \
     i.source, i.acceptance_criteria, i.decision_question, i.decision_rationale, \
     i.decision_supersedes, i.waiting_on, i.requested_by, i.callback_session, \
     i.callback_prompt, i.callback_state, i.callback_message_id, \
     i.callback_fired_at, i.callback_error, i.ask_actor, \
     i.lease_owner, i.lease_acquired_at, i.lease_heartbeat_at, \
     i.lease_expires_at, COALESCE(i.lease_generation,0)";

/// Read an INTEGER-typed timestamp column that some row may hold as REAL or TEXT.
///
/// `updated` is declared INTEGER and every writer is supposed to store one, so
/// `r.get::<_, i64>()` reads it — and rusqlite's `FromSql` is strict per storage
/// type, so ONE row holding a REAL fails the whole query. On 2026-08-30 three
/// rows written by the queue-disposition job with an f64 timestamp took
/// `GET /api/board` down fleet-wide with `Invalid column type Real at index: 6,
/// name: updated`: 12,959 correct rows, 3 wrong ones, and the board served a
/// 500 to every session.
///
/// The writer is fixed. This is the second half, and it is the one that matters:
/// a list read over ~13,000 rows must not be all-or-nothing on the storage type
/// of a single cell. Same shape `last_verified_at` already uses below for the
/// Python-era TEXT case — that precedent existed and this column did not have it.
fn ts_i64(r: &Row<'_>, idx: usize) -> rusqlite::Result<i64> {
    Ok(match r.get::<_, rusqlite::types::Value>(idx)? {
        rusqlite::types::Value::Integer(n) => n,
        rusqlite::types::Value::Real(f) => f as i64,
        // A NUMBER IN A DIFFERENT STORAGE CLASS IS THE SAME TIMESTAMP.
        // TEXT THAT IS NOT A NUMBER IS NOT A TIMESTAMP AT ALL (AMUX-3906).
        //
        // The point of this helper is that one row written as f64 must not fail
        // a 13,000-row list read, because the VALUE is right and only its
        // storage class is wrong. `'not-an-integer'` is a different situation:
        // there is no timestamp in the cell, and substituting 0 invents one —
        // the card then renders as 1970 and the corruption is never seen.
        //
        // It also silently disarmed a probe. `board_probe_fails_on_a_row_the_
        // mapper_cannot_decode` (AF-332) corrupts `created` to exactly that
        // string to prove /health's board read is not a liveness ping; with
        // `unwrap_or(0.0)` the row decoded fine and the probe went green on a
        // database it was meant to call broken.
        rusqlite::types::Value::Text(t) => {
            let t = t.trim();
            t.parse::<f64>().map(|f| f as i64).map_err(|_| {
                rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    rusqlite::types::Type::Text,
                    format!("timestamp column holds non-numeric text {t:?}").into(),
                )
            })?
        }
        rusqlite::types::Value::Null => 0,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                idx,
                other.data_type(),
                "timestamp column holds a value that is not a number".into(),
            ))
        }
    })
}

fn issue_from_row(r: &Row<'_>) -> rusqlite::Result<IssueRow> {
    let depends_raw: Option<String> = r.get(19)?;
    let depends_on = depends_raw
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
        .map(|v| {
            v.into_iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let tags_csv: Option<String> = r.get(28)?;
    let tags = tags_csv
        .unwrap_or_default()
        .split(',')
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    Ok(IssueRow {
        id: r.get(0)?,
        title: r.get(1)?,
        desc: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        status: r.get(3)?,
        session: r.get(4)?,
        creator: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        due: r.get(6)?,
        // `created` IS THE SAME SHAPE AS `updated` AND WAS LEFT STRICT
        // (AMUX-3906). AF-317's fix made `updated` tolerant because that is the
        // column three queue-disposition rows had written as f64, taking
        // GET /api/board down fleet-wide over 3 bad cells in ~13,000 rows. The
        // column NEXT TO IT is declared INTEGER, read strictly, and carries the
        // identical all-or-nothing failure — a fix to the instance rather than
        // to the class. Nothing had written a REAL there yet, which is the only
        // reason it had not fired.
        created: ts_i64(r, 7)?,
        updated: ts_i64(r, 8)?,
        owner_type: r
            .get::<_, Option<String>>(9)?
            .unwrap_or_else(|| "human".into()),
        due_time: r.get(10)?,
        pinned: r.get(11)?,
        gcal_event_id: r.get(12)?,
        pos: r.get(13)?,
        notified: r.get(14)?,
        gate: r.get(15)?,
        shepherd: r.get(16)?,
        item_type: r
            .get::<_, Option<String>>(17)?
            .unwrap_or_else(|| "code".into()),
        archived: r.get(18)?,
        depends_on,
        reviewer: r.get(20)?,
        log: r.get(21)?,
        rev: r.get(22)?,
        source_ref: r.get(23)?,
        evidence: r.get(29)?,
        ask_type: r.get(30)?,
        ask_question: r.get(31)?,
        ask_unblocks: r.get(32)?,
        entered_state_at: r.get(36)?,
        blocked_on: r.get(37)?,
        source: r.get(38)?,
        acceptance_criteria: r.get(39)?,
        decision_question: r.get(40)?,
        decision_rationale: r.get(41)?,
        decision_supersedes: r.get(42)?,
        waiting_on: r.get(43)?,
        requested_by: r.get(44)?,
        callback_session: r.get(45)?,
        callback_prompt: r.get(46)?,
        callback_state: r.get(47)?,
        callback_message_id: r.get(48)?,
        callback_fired_at: r.get(49)?,
        callback_error: r.get(50)?,
        ask_actor: r.get(51)?,
        lease_owner: r.get(52)?,
        lease_acquired_at: r.get(53)?,
        lease_heartbeat_at: r.get(54)?,
        lease_expires_at: r.get(55)?,
        lease_generation: r.get(56)?,
        next_action: r.get(33)?,
        last_result: r.get(34)?,
        unresolved: r.get(35)?,
        // Some Python-era databases stored this column as TEXT despite the
        // schema saying INTEGER (legacy-data mismatch, not a live schema
        // bug) — rusqlite's FromSql is strict per storage type, so EITHER
        // `Option<i64>` alone (fails on legacy TEXT) or `Option<String>`
        // alone (fails on the normal, correct INTEGER case — the majority)
        // errors on one side or the other. Reading as the type-erased
        // `Value` and matching both storage shapes is the only form that
        // works for both; unparseable/other becomes None rather than
        // crashing on startup.
        last_verified_at: match r.get::<_, rusqlite::types::Value>(24)? {
            rusqlite::types::Value::Integer(n) => Some(n),
            rusqlite::types::Value::Text(s) => match s.trim().parse::<i64>() {
                Ok(n) => Some(n),
                Err(_) => {
                    // SAY THAT A VALUE WAS THERE AND COULD NOT BE READ. None
                    // here renders as "never verified", which is a claim about
                    // the card rather than about the read, and it is
                    // indistinguishable from the honest NULL below. Any output
                    // that can read empty has to publish whether the
                    // measurement ran (.claude/rules/ethos.md rule 4).
                    tracing::warn!(
                        raw = %s,
                        "last_verified_at holds text that is not an integer — reporting the \
                         card as never verified, which may be wrong; this is legacy data, \
                         not a live schema bug"
                    );
                    None
                }
            },
            // Null is genuine absence: the card really has never been verified,
            // and warning on it would fire for most of the board.
            rusqlite::types::Value::Null => None,
            other => {
                tracing::warn!(
                    kind = ?std::mem::discriminant(&other),
                    "last_verified_at holds neither an integer, text nor null"
                );
                None
            }
        },
        version: r.get(25)?,
        epic: r.get(26)?,
        closed_at: r.get(27)?,
        tags,
        // Positional mapping only; the AF-346 prefix flag is read BY NAME in
        // `hydrate_light`, which is the only place it can be true.
        desc_prefixed: None,
    })
}

/// One card by semantic id, tags joined, soft-delete filtered.
pub fn get_issue(conn: &Connection, id: &str) -> rusqlite::Result<Option<IssueRow>> {
    conn.query_row(
        &format!(
            "SELECT {COLS} FROM issues i LEFT JOIN issue_tags t ON t.issue_id = i.id \
             WHERE i.id = ?1 AND i.deleted IS NULL GROUP BY i.id"
        ),
        params![id],
        issue_from_row,
    )
    .optional()
}

/// Archived filter for the list (`archived` query param), Python's grammar
/// (amux-server.py:14025): absent/"" = no filter, truthy = archived-only,
/// any other value = non-archived only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchivedFilter {
    /// Only archived=0 rows (`archived=0` — and any other non-truthy value).
    ActiveOnly,
    /// Only archived=1 rows (`archived=1`/`true`/`yes`).
    ArchivedOnly,
    /// No filter (the `archived` param absent or empty).
    All,
}

/// Filtered, Python-sorted board list. Filters run BEFORE any terminal cap
/// (the AC-291/AC-301 lesson: cap the filtered set, not the population it is
/// drawn from) — [`cap_terminal`] is a separate step the API applies after.
/// Status filter values are canonicalized on both sides so `needs_you`
/// matches a `needsyou` row.
/// AF-332: a BOUNDED board read through the REAL row mapper, for /health.
///
/// WHY NOT `SELECT 1`. On 2026-08-30 `GET /api/board` returned 500 to every
/// session in the fleet for ~20 minutes and nothing alarmed. The failure was in
/// ROW MAPPING, not in the query or the connection, so `current_rev()` answered
/// fine and `/health` stayed green throughout. A liveness probe that does not
/// deserialize a row cannot see that class at all, and this one exists
/// specifically to see it: same `COLS`, same `issue_from_row`, so a schema
/// drift or a serializer panic fails HERE the way it fails in `list_issues`.
///
/// `LIMIT 1` because the point is to exercise the path, not to measure the
/// board. /health is polled often and `list_issues` is unbounded.
///
/// Returns the number of rows actually mapped, so the caller can distinguish
/// "mapped a row" from "the table is empty" - which are the same `ok` to a
/// probe that only reports success, and different facts (AF-320).
pub fn probe_board_read(conn: &Connection) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM issues i LEFT JOIN issue_tags t ON t.issue_id = i.id \
         WHERE i.deleted IS NULL GROUP BY i.id LIMIT 1"
    ))?;
    let mut mapped = 0usize;
    for row in stmt.query_map([], issue_from_row)? {
        row?;
        mapped += 1;
    }
    Ok(mapped)
}

/// Columns the PLANNER needs, and no others (AMUX-4757).
///
/// `COLS` above carries ~55 columns including `desc`, `log`, `evidence`,
/// `acceptance_criteria` and the whole `decision_*` and `callback_*` families.
/// The orchestrator tick loads every active board row through it and uses none
/// of that text: `to_task` copies `desc` into the Task and nothing in the
/// planning path reads it, because the assignment path re-reads the card by id
/// (`context::task_by_internal_id`) to build a worker's context.
///
/// Measured on the live board, 2026-09-18: the full projection materialises
/// ~113 MB per tick against ~3.1 MB here, and the tick runs roughly every 3
/// seconds. That is the CPU `runtime_job_blocking_poll` was reporting.
const PLANNING_COLS: &str = "i.id, i.title, i.status, i.session, i.creator, \
     i.created, i.updated, i.type, COALESCE(i.archived,0), COALESCE(i.pinned,0), \
     COALESCE(i.pos,0), i.depends_on, i.reviewer, COALESCE(i.version,0), \
     i.lease_owner, GROUP_CONCAT(t.tag)";

/// A board row reduced to what planning needs.
///
/// `task.desc` IS ALWAYS EMPTY on rows from [`planning_tasks`]. That is not a
/// card with no description; it is a column this query does not read. Anything
/// that needs the text must load the card by id. The field cannot be made
/// absent — `Task::desc` is a `String` — so the name of the constructor and
/// this paragraph are the only warning available, which is why it is stated
/// twice.
pub struct PlanningRow {
    pub task: Task,
    /// The RAW status string, kept because `to_task` maps an unmodelled column
    /// to `Blocked` and the caller warns using the original spelling.
    pub raw_status: String,
    /// The owning lane as stored, before the caller maps it to a `WorkerId`.
    pub session: Option<String>,
}

/// The read [`planning_tasks`] runs, answered by idx_issues_planning (AF-1006).
fn planning_sql() -> String {
    format!(
        "SELECT {PLANNING_COLS} FROM issues i LEFT JOIN issue_tags t ON t.issue_id = i.id \
         WHERE i.deleted IS NULL GROUP BY i.id"
    )
}

/// Every board row as a planning `Task`, without the heavy text columns.
///
/// Ordering, filtering and the `to_task` mapping match [`list_issues`] exactly;
/// only the column list differs. A divergence here would be a planner that
/// disagrees with the board about which cards exist, so the shared pieces
/// (`board_order`, `parse_status`, `core_item_type`, `internal_id`) are called
/// rather than restated.
pub fn planning_tasks(
    conn: &Connection,
    archived: ArchivedFilter,
) -> rusqlite::Result<Vec<PlanningRow>> {
    let mut stmt = conn.prepare(&planning_sql())?;
    let mut rows: Vec<(i64, f64, i64, PlanningRow)> = Vec::new();
    let mapped = stmt.query_map([], |r| {
        let archived_flag: i64 = r.get(8)?;
        let pinned: i64 = r.get(9)?;
        let pos: f64 = r.get(10)?;
        let updated = ts_i64(r, 6)?;
        let depends_raw: Option<String> = r.get(11)?;
        let depends_on: Vec<String> = depends_raw
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
            .map(|v| {
                v.into_iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let tags_csv: Option<String> = r.get(15)?;
        let tags: Vec<String> = tags_csv
            .unwrap_or_default()
            .split(',')
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let id: String = r.get(0)?;
        let raw_status: String = r.get(2)?;
        let creator: String = r.get(4)?;
        let reviewer: Option<String> = r.get(12)?;
        let lease_owner: Option<String> = r.get(14)?;
        let item_type: String = r.get(7)?;
        let task = Task {
            id: internal_id(&id),
            title: r.get(1)?,
            // NOT LOADED. See PlanningRow.
            desc: String::new(),
            status: parse_status(&raw_status).unwrap_or(TaskStatus::Blocked),
            worker: lease_owner
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(crate::orchestrator::runtime::foreign_worker_id),
            item_type: core_item_type(&item_type),
            creator: if creator.trim().is_empty() {
                Actor::System {
                    component: "python-board".into(),
                }
            } else {
                Actor::Human { name: creator }
            },
            created_at: ts(ts_i64(r, 5)?),
            updated_at: ts(updated),
            archived: archived_flag != 0,
            pinned: pinned != 0,
            depends_on: depends_on.iter().map(|d| internal_id(d)).collect(),
            reviewer: reviewer.map(|n| Actor::Human { name: n }),
            gate_override: None,
            tags,
            version: u64::try_from(r.get::<_, i64>(13)?).unwrap_or(0),
        };
        Ok((
            pinned,
            pos,
            updated,
            PlanningRow {
                task,
                raw_status,
                session: r.get(3)?,
            },
        ))
    })?;
    for row in mapped {
        let row = row?;
        match archived {
            ArchivedFilter::ActiveOnly if row.3.task.archived => continue,
            ArchivedFilter::ArchivedOnly if !row.3.task.archived => continue,
            _ => {}
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| board_order(a.0, a.1, a.2, b.0, b.1, b.2));
    Ok(rows.into_iter().map(|(_, _, _, r)| r).collect())
}

/// Every RAW status spelling that canonicalises to `wanted` (AMUX-4757).
///
/// `parse_status` is a closed alias table, so this set is exact rather than a
/// guess: `doing` is also stored as `wip`, `in_progress` and `inprogress`, and
/// a filter for `doing` has always matched all four because `list_issues`
/// canonicalises both sides before comparing. An UNMODELLED status (an operator
/// column `parse_status` does not know) canonicalises to its own trimmed
/// lowercase, so it matches only itself.
///
/// This exists so the status filter can be pushed into SQL. It must stay
/// EXACT in one direction specifically: missing a spelling here would silently
/// drop rows the Rust filter would have kept, which is why every alias in the
/// table has a cell.
fn raw_spellings_for(wanted: &str) -> Vec<String> {
    let want = wanted.trim().to_lowercase();
    let Some(target) = parse_status(&want) else {
        return vec![want];
    };
    const ALIASES: &[&str] = &[
        "backlog",
        "todo",
        "doing",
        "wip",
        "in_progress",
        "inprogress",
        "review",
        "in_review",
        "inreview",
        "in review",
        "needsyou",
        "needs_you",
        "blocked",
        "done",
        "resolved",
        "complete",
        "completed",
        "closed",
        "verified",
        "discarded",
        "armed",
        "quarantined",
    ];
    ALIASES
        .iter()
        .filter(|a| parse_status(a) == Some(target))
        .map(|a| a.to_string())
        .collect()
}

pub fn list_issues(
    conn: &Connection,
    status_filter: &[String],
    session_filter: &[String],
    archived: ArchivedFilter,
) -> rusqlite::Result<Vec<IssueRow>> {
    // PUSH THE STATUS FILTER INTO SQL (AMUX-4757). The Rust filter below is
    // unchanged and remains the authority; this only stops the query
    // materialising rows it is about to discard. board-drive calls this SIX
    // times per tick with a status filter, and each call was reading all 19,632
    // active rows across ~55 columns — 113 MB materialised, measured on the
    // live board, per call.
    //
    // The narrowing is exact, not conservative: `raw_spellings_for` enumerates
    // the closed alias table `parse_status` matches on, so SQL selects exactly
    // the rows the Rust comparison would keep.
    let sql_status: Vec<String> = status_filter
        .iter()
        .flat_map(|s| raw_spellings_for(s))
        .collect();
    let where_status = if sql_status.is_empty() {
        String::new()
    } else {
        let marks = vec!["?"; sql_status.len()].join(",");
        format!(" AND LOWER(TRIM(i.status)) IN ({marks})")
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM issues i LEFT JOIN issue_tags t ON t.issue_id = i.id \
         WHERE i.deleted IS NULL{where_status} GROUP BY i.id"
    ))?;
    let canon = |s: &str| -> String {
        parse_status(s)
            .map(|st| db_status_spelling(st).to_string())
            .unwrap_or_else(|| s.trim().to_lowercase())
    };
    let want_status: Vec<String> = status_filter.iter().map(|s| canon(s)).collect();
    let mut rows = Vec::new();
    for row in stmt.query_map(
        rusqlite::params_from_iter(sql_status.iter()),
        issue_from_row,
    )? {
        let row = row?;
        if !want_status.is_empty() && !want_status.contains(&canon(&row.status)) {
            continue;
        }
        if !session_filter.is_empty()
            && !session_filter.contains(&row.session.clone().unwrap_or_default())
        {
            continue;
        }
        match archived {
            ArchivedFilter::ActiveOnly if row.archived != 0 => continue,
            ArchivedFilter::ArchivedOnly if row.archived == 0 => continue,
            _ => {}
        }
        rows.push(row);
    }
    // Python sort: pinned first, then explicitly-positioned (pos != 0) by pos
    // ascending, then the rest by updated descending.
    rows.sort_by(|a, b| board_order(a.pinned, a.pos, a.updated, b.pinned, b.pos, b.updated));
    Ok(rows)
}

/// The one Python board ordering, shared by [`list_issues`] and the light pass
/// in [`list_issues_capped`] so the two can never sort differently: pinned
/// first, then explicitly-positioned (pos != 0) by pos ascending, then updated
/// descending.
fn board_order(
    a_pinned: i64,
    a_pos: f64,
    a_updated: i64,
    b_pinned: i64,
    b_pos: f64,
    b_updated: i64,
) -> std::cmp::Ordering {
    b_pinned
        .cmp(&a_pinned)
        .then_with(|| i32::from(a_pos == 0.0).cmp(&i32::from(b_pos == 0.0)))
        .then_with(|| {
            a_pos
                .partial_cmp(&b_pos)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .then_with(|| b_updated.cmp(&a_updated))
}

/// Filter/sort/cap fields only — what [`list_issues_capped`]'s first pass
/// reads for every row, so the prose columns (desc 23MB+, log 3.5MB on the
/// live table) are decoded only for rows that actually ship.
struct LightRow {
    id: String,
    status: String,
    session: Option<String>,
    archived: i64,
    pinned: i64,
    pos: f64,
    updated: i64,
}

/// [`list_issues`] + [`cap_terminal`] fused, decoding heavy columns only for
/// survivors (AMUX-3491). The single-pass shape decoded EVERY undeleted row's
/// desc+log — 8,335 rows / ~27MB of prose on the live DB — to ship the 1,657
/// that survive the default filter+cap, and it did so on every list request:
/// 215ms avg where 2026-08-09 measured 28ms, tracking table growth rather
/// than payload size (30MB and 0.7MB responses cost the same ~250ms).
///
/// Pass 1 reads only [`LightRow`] columns, applies the same canon filters,
/// the same [`board_order`], and the same cap; pass 2 hydrates the kept ids
/// chunk-wise through the identical COLS+tags query [`get_issue`] uses.
/// Returns `(kept, terminal_total, terminal_kept)` — [`cap_terminal`]'s exact
/// contract. A row deleted between the passes is dropped, which is the same
/// answer a request a moment later would give.
pub fn list_issues_capped(
    conn: &Connection,
    status_filter: &[String],
    session_filter: &[String],
    archived: ArchivedFilter,
    done_limit: i64,
    prose: Prose,
) -> rusqlite::Result<(Vec<IssueRow>, usize, usize)> {
    let light = light_rows(conn, status_filter, session_filter, archived)?;
    let (kept_light, term_total, term_kept) =
        cap_terminal_by(light, done_limit, |r| &r.status, |r| r.updated);
    Ok((
        hydrate_light(conn, &kept_light, prose)?,
        term_total,
        term_kept,
    ))
}

/// How many rows [`list_issues_capped`] would return, from the same selection
/// and cap, without hydrating any of them.
pub fn count_issues_capped(
    conn: &Connection,
    status_filter: &[String],
    session_filter: &[String],
    archived: ArchivedFilter,
    done_limit: i64,
) -> rusqlite::Result<usize> {
    let light = light_rows(conn, status_filter, session_filter, archived)?;
    let (kept, _, _) = cap_terminal_by(light, done_limit, |r| &r.status, |r| r.updated);
    Ok(kept.len())
}

/// [`list_issues_capped`]'s sibling with [`sse_terminal_quota`] semantics
/// instead of the lumped cap (AMUX-3503): verified keeps its own 300-floor
/// quota so a bulk-verify stays visible, done/discarded share `done_limit`.
/// The dashboard poll uses this (`?quota=1`) now that it renders from the
/// fetch path rather than the retired SSE full-push.
pub fn list_issues_quota(
    conn: &Connection,
    status_filter: &[String],
    session_filter: &[String],
    archived: ArchivedFilter,
    done_limit: usize,
    prose: Prose,
) -> rusqlite::Result<Vec<IssueRow>> {
    let light = light_rows(conn, status_filter, session_filter, archived)?;
    let kept_light = terminal_quota_by(light, done_limit, |r| &r.status, |r| r.updated);
    hydrate_light(conn, &kept_light, prose)
}

/// The list's rows for just these ids, under the same filters and order.
/// Built on the list's own loader so a card it returns is exactly a card the
/// unrestricted list would have shown; no terminal cap, since the caller named
/// the cards. Used by the dashboard's change feed (`?ids=`).
pub fn list_issues_by_ids(
    conn: &Connection,
    status_filter: &[String],
    session_filter: &[String],
    archived: ArchivedFilter,
    ids: &[String],
    prose: Prose,
) -> rusqlite::Result<Vec<IssueRow>> {
    let want: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let light: Vec<LightRow> = light_rows(conn, status_filter, session_filter, archived)?
        .into_iter()
        .filter(|r| want.contains(r.id.as_str()))
        .collect();
    hydrate_light(conn, &light, prose)
}

/// The selection `light_rows` runs. Unfiltered, it is answered entirely by
/// idx_issues_planning (AF-1144).
fn light_rows_sql(lanes: usize) -> String {
    format!(
        "SELECT i.id, i.status, i.session, COALESCE(i.archived,0), COALESCE(i.pinned,0), \
                COALESCE(i.pos,0), i.updated \
         FROM issues i WHERE i.deleted IS NULL{} ORDER BY i.id",
        if lanes > 0 {
            format!(" AND i.session IN ({})", vec!["?"; lanes].join(","))
        } else {
            String::new()
        }
    )
}

/// The columns the board's stale check reads, for its ETag.
pub struct StaleProbeRow {
    pub id: String,
    pub status: String,
    pub session: Option<String>,
    pub updated: i64,
}

/// Every undeleted in-progress row, by id, as a [`StaleProbeRow`] (served by
/// idx_issues_status, so a board poll does not scan the whole table).
pub fn in_progress_touch_rows(conn: &Connection) -> rusqlite::Result<Vec<StaleProbeRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, status, session, updated FROM issues \
         WHERE deleted IS NULL AND status IN ('doing','review') ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(StaleProbeRow {
            id: r.get(0)?,
            status: r.get(1)?,
            session: r.get(2)?,
            updated: ts_i64(r, 3)?,
        })
    })?;
    rows.collect()
}

/// Pass 1 shared by the capped and quota lists: filter + sort over the
/// no-prose columns. ONE loader on purpose — two spellings of the filter
/// canon or the sort would drift exactly the way the predicate rule warns.
fn light_rows(
    conn: &Connection,
    status_filter: &[String],
    session_filter: &[String],
    archived: ArchivedFilter,
) -> rusqlite::Result<Vec<LightRow>> {
    let canon = |s: &str| -> String {
        parse_status(s)
            .map(|st| db_status_spelling(st).to_string())
            .unwrap_or_else(|| s.trim().to_lowercase())
    };
    let want_status: Vec<String> = status_filter.iter().map(|s| canon(s)).collect();
    // ORDER BY i.id matches the practical row order of the joined GROUP BY
    // query in list_issues, so ties in board_order break identically on both
    // paths (sort_by is stable; the input order is the tiebreaker).
    // A lane's read goes through idx_issues_session (2026-10-31: GET
    // /api/board?session=mxp-gs12 took 5-72 s for 243 cards, because this
    // scanned all ~30k rows of a 14.7 GB database, whose rows carry desc and
    // log inline, and dropped other lanes in Rust; pread was the profile).
    let started = std::time::Instant::now();
    let by_lane = !session_filter.is_empty();
    let mut stmt = conn.prepare(&light_rows_sql(session_filter.len()))?;
    let mut light: Vec<LightRow> = Vec::new();
    for row in stmt.query_map(rusqlite::params_from_iter(session_filter.iter()), |r| {
        Ok(LightRow {
            id: r.get(0)?,
            status: r.get(1)?,
            session: r.get(2)?,
            archived: r.get(3)?,
            pinned: r.get(4)?,
            pos: r.get(5)?,
            updated: ts_i64(r, 6)?,
        })
    })? {
        let row = row?;
        if !want_status.is_empty() && !want_status.contains(&canon(&row.status)) {
            continue;
        }
        if !session_filter.is_empty()
            && !session_filter.contains(&row.session.clone().unwrap_or_default())
        {
            continue;
        }
        match archived {
            ArchivedFilter::ActiveOnly if row.archived != 0 => continue,
            ArchivedFilter::ArchivedOnly if row.archived == 0 => continue,
            _ => {}
        }
        light.push(row);
    }
    light.sort_by(|a, b| board_order(a.pinned, a.pos, a.updated, b.pinned, b.pos, b.updated));
    let ms = started.elapsed().as_millis();
    if ms > 2000 {
        tracing::warn!(target: "amux::board", ms, rows = light.len(), by_lane, measured = true, n_considered = light.len(),
            verdict = "board_light_rows_slow", "the board's row selection took over 2 s");
    }
    Ok(light)
}

/// How much of `desc` a list hydration needs (AF-346).
///
/// `/api/board` hydrated 37.6 MB of prose per call, measured 2026-09-04 over
/// the 8,260 rows a default call keeps, for a response that ships none of it.
/// The slim body does not ship `desc`, but it ships FIVE derivations of it, so
/// the obvious fix (stop selecting the column) blanked every card preview on
/// the fleet dashboard when it was tried: a99955f7, reverted by b1227af0.
///
/// This is the version that keeps all five exact. Four of them need at most a
/// bounded prefix or the (much smaller) `log`; the fifth, `needsyou_note`,
/// needs whole prose only for rows that actually carry a marker.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Prose {
    /// Every row's `desc` in full. What every caller got before AF-346.
    Full,
    /// A bounded prefix, plus whole `desc` for the rows that need it. Only
    /// correct for a caller that ships `list_body(.., slim = true)`.
    SlimDerivations,
}

/// Characters of `desc` hydrated for a row the slim list will only derive from.
///
/// 512 rather than 120 (the `desc_head` cap) because the head is the first
/// NON-EMPTY line, so leading blank lines have to fit too. Verified against
/// every live card: `desc_head` computed from a 512-char prefix is identical to
/// the same computation over the whole string on 8,260 of 8,260 rows. The guard
/// that would catch a regression here is
/// `a_prefixed_desc_produces_the_same_slim_derivations_as_a_whole_one`, which
/// fails on `desc_head` if this number shrinks.
const DESC_PREFIX_CHARS: usize = 512;

/// The nine marker spellings `list_body`'s `needsyou_note` accepts, as a SQL
/// predicate over both prose columns.
///
/// It must stay a SUPERSET of what the extractor matches, which it is: the
/// extractor requires the same nine literals, so a row this misses cannot
/// contain one. Over-hydrating is free; under-hydrating silently drops a card's
/// question from the owner view.
///
/// THE COLON IS LOAD-BEARING. A `%needs%` predicate was measured and rejected
/// on 2026-08-30 for matching 4,725 of 8,260 rows and saving 17%. With the
/// colon the same nine spellings match 287, holding 6.9% of the prose, and 367
/// of the 371 matches across the whole table really do yield a note.
fn needsyou_marker_sql() -> String {
    const MARKERS: [&str; 9] = [
        "needs-you:",
        "needs you:",
        "needsyou:",
        "needs-ethan:",
        "needs ethan:",
        "needsethan:",
        "needs-human:",
        "needs human:",
        "needshuman:",
    ];
    let mut parts: Vec<String> = Vec::new();
    for col in ["i.\"desc\"", "i.log"] {
        for m in MARKERS {
            parts.push(format!("COALESCE({col},'') LIKE '%{m}%'"));
        }
    }
    parts.join(" OR ")
}

/// `COLS` with the `desc` column swapped for `expr`, aliased back to `desc`.
///
/// Runtime substitution rather than a second hand-maintained column list: two
/// spellings of fifty columns drift, and the drift would be a wrong VALUE in
/// some field nobody is looking at. `cols_names_desc_exactly_once` fails if a
/// future edit renames or duplicates the needle, so a silent no-match is not
/// available.
fn cols_with_desc(expr: &str) -> String {
    let out = COLS.replacen(DESC_COL, expr, 1);
    debug_assert_ne!(out, COLS, "COLS no longer contains {DESC_COL}");
    out
}

/// The exact text `COLS` uses for the desc column. Named so the test and the
/// substitution cannot disagree about it.
const DESC_COL: &str = "i.\"desc\"";

/// Pass 2: hydrate survivors only, preserving pass-1 order. Chunked well
/// under SQLITE_MAX_VARIABLE_NUMBER's historical floor of 999.
fn hydrate_light(
    conn: &Connection,
    kept_light: &[LightRow],
    prose: Prose,
) -> rusqlite::Result<Vec<IssueRow>> {
    // The projection and the two extra numbers, or neither. Building both here
    // keeps the "when is desc a prefix" decision in ONE place: the CASE below
    // chose the projection, and a row is prefixed exactly when what it returned
    // is SHORTER than its whole length (see the read side for why `<` decides
    // it on every row, NUL-bearing ones included).
    //
    // The CASE is evaluated ONCE per row (AMUX-5374). It used to be evaluated
    // twice, once for the projection and once for a `d_prefixed` flag, and each
    // evaluation is eighteen LIKE scans over desc and log. On the nightly's
    // 10k-card corpus the slim query took 170ms against 65ms for the FULL one,
    // so the optimization cost more than the prose it saved.
    let (cols, prefixed) = match prose {
        Prose::Full => (COLS.to_string(), false),
        Prose::SlimDerivations => {
            // Every marker spelling contains "need", and SQLite's LIKE and
            // lower() both fold ASCII case only, so this one pass is a NECESSARY
            // condition for the eighteen LIKEs: a row it rejects cannot match
            // any of them. Measured 2026-09-30 on the 10k corpus: 98ms vs 131ms
            // with the LIKEs alone, same rows hydrated whole.
            //
            // Two LIKEs, not instr(lower(desc||' '||log)): same ASCII case
            // fold, and the ' ' separator meant no match could span the two
            // columns anyway, so the rows selected are identical. It skips
            // building a lowered copy of both columns per row. Measured
            // 2026-10-10 on the live board's 2,330-row default page: 49ms ->
            // 33ms, 1,268 rows either way.
            let marker = format!(
                "((COALESCE(i.\"desc\",'') LIKE '%need%' OR COALESCE(i.log,'') LIKE '%need%') AND ({}))",
                needsyou_marker_sql()
            );
            // WHY A NUL ESCAPES TO THE FULL COLUMN. SQLite's LENGTH() on TEXT
            // stops at the first NUL byte, so `desc_len` would be short for any
            // card carrying one. Two live cards do today (MF-563: a NUL at
            // offset 3,561 of 10,063 chars, so LENGTH reports 3,561;
            // AMUX-2925: ten of them, first at 410 of 2,413). NULs arrive from
            // pasted terminal output and will recur, and `instr(desc, char(0))`
            // isolates exactly those two rows out of 8,260. Hydrating them
            // whole is cheaper than shipping a quietly wrong length.
            let full_desc_when = format!("instr(COALESCE(i.\"desc\",''), char(0)) > 0 OR {marker}");
            // A desc no longer than the prefix IS its own prefix, so it comes back
            // whole without asking the marker question at all. On a board of
            // ordinary cards that is most rows, and it took the nightly
            // corpus's slim query from 107ms to 84ms, against 73ms for the
            // full one (AMUX-5374). LENGTH stops at a NUL, so a NUL-bearing
            // desc can land here too, and it is returned whole, which is what
            // the NUL arm below wants anyway.
            let desc_expr = format!(
                "CASE WHEN LENGTH(COALESCE(i.\"desc\",'')) <= {DESC_PREFIX_CHARS} THEN i.\"desc\" \
                 WHEN {full_desc_when} THEN i.\"desc\" \
                 ELSE substr(COALESCE(i.\"desc\",''), 1, {DESC_PREFIX_CHARS}) END"
            );
            // `desc_len` is only READ when the row was prefixed, and the CASE
            // above guarantees a prefixed row has no NUL, so plain LENGTH() is
            // exact on every row that uses it.
            // `d_folded` is read only for a row that came back CUT, and a cut
            // row is longer than the prefix, so the count is skipped (0) for
            // every row the first arm above returned whole. The REPLACE count
            // also runs only when a column contains the token: it summed to 0
            // over all 2,330 live default-page rows and cost 77ms, the largest
            // single term of this query (2026-10-10, AMUX-5712). A token split
            // across the desc/log seam is the one case the guard reads as 0;
            // it is an artifact of joining them with no separator.
            let extra = format!(
                ", LENGTH(COALESCE(i.\"desc\",'')) AS d_len, \
                 CASE WHEN LENGTH(COALESCE(i.\"desc\",'')) <= {DESC_PREFIX_CHARS} THEN 0 \
                 WHEN instr(COALESCE(i.\"desc\",''),'New task:') = 0 \
                  AND instr(COALESCE(i.log,''),'New task:') = 0 THEN 0 ELSE \
                 (LENGTH(COALESCE(i.\"desc\",'')||COALESCE(i.log,'')) \
                  - LENGTH(REPLACE(COALESCE(i.\"desc\",'')||COALESCE(i.log,''),'New task:',''))) / 9 \
                 END AS d_folded"
            );
            (format!("{}{}", cols_with_desc(&desc_expr), extra), true)
        }
    };
    let mut by_id: std::collections::HashMap<String, IssueRow> = std::collections::HashMap::new();
    for chunk in kept_light.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        // Tags by correlated subquery rather than LEFT JOIN + GROUP BY: one
        // row per id either way (id is the primary key), without the
        // aggregate pass over the joined rows. 51ms -> 40ms over the nightly
        // corpus's 6,652 default-page rows (AMUX-5712).
        let cols = cols.replace(
            "GROUP_CONCAT(t.tag)",
            "(SELECT GROUP_CONCAT(t.tag) FROM issue_tags t WHERE t.issue_id = i.id)",
        );
        let mut stmt = conn.prepare(&format!(
            "SELECT {cols} FROM issues i WHERE i.deleted IS NULL AND i.id IN ({marks})"
        ))?;
        let params: Vec<&dyn rusqlite::types::ToSql> = chunk
            .iter()
            .map(|r| &r.id as &dyn rusqlite::types::ToSql)
            .collect();
        // Read the derived columns BY NAME. `issue_from_row` maps fifty columns
        // positionally, so appending to that list by index is a standing invite
        // to an off-by-one that silently reads the neighbouring field.
        let rows = stmt.query_map(params.as_slice(), |r| {
            let mut row = issue_from_row(r)?;
            if prefixed {
                // PREFIXED EXACTLY WHEN WHAT CAME BACK IS SHORTER THAN THE WHOLE.
                // A truncated row returns DESC_PREFIX_CHARS against a longer
                // `d_len`. A whole row returns exactly `d_len`, or MORE when it
                // carries a NUL (LENGTH stops at the first one, chars() does
                // not), and a NUL row is always hydrated whole. So `<` is false
                // for every whole row and true for every cut one, and a short
                // desc (prefix == whole) takes the ordinary None arm.
                let d_len = r.get::<_, i64>("d_len")?.max(0) as usize;
                if row.desc.chars().count() < d_len {
                    row.desc_prefixed = Some(DescPrefixed {
                        desc_len: d_len,
                        folded_n: r.get::<_, i64>("d_folded")?.max(0) as usize,
                    });
                }
            }
            Ok(row)
        })?;
        for row in rows {
            let row = row?;
            by_id.insert(row.id.clone(), row);
        }
    }
    Ok(kept_light
        .iter()
        .filter_map(|l| by_id.remove(&l.id))
        .collect())
}

/// The Python `_BOARD_TERMINAL` set for the done_limit cap. NOTE: this is
/// the PAYLOAD-size cap's notion of terminal (done/verified/discarded, per
/// `_cap_terminal`), which is narrower than core's `is_terminal` — `done` is
/// capped although semantically non-terminal, and `quarantined` is included
/// here as the Rust addition core introduced (Python has no such status, so
/// no Python row can ever carry it).
fn cap_terminal_status(raw: &str) -> bool {
    matches!(
        raw.trim().to_lowercase().as_str(),
        "done" | "verified" | "discarded" | "quarantined"
    )
}

/// Cap terminal-status items to the `limit` most recently updated, AFTER
/// filtering — Python `_cap_terminal`, ported with its exact return contract:
/// `(kept, terminal_total, terminal_kept)`, `limit <= 0` -> uncapped with
/// `(_, 0, 0)`. Active items are never capped; order is preserved.
pub fn cap_terminal(items: Vec<IssueRow>, limit: i64) -> (Vec<IssueRow>, usize, usize) {
    cap_terminal_by(items, limit, |r| &r.status, |r| r.updated)
}

/// The cap algorithm itself, generic over the two fields it reads so
/// [`list_issues_capped`]'s light pass runs the IDENTICAL logic (not a
/// re-derivation that can drift — the predicate-sharing rule).
fn cap_terminal_by<T>(
    items: Vec<T>,
    limit: i64,
    status_of: impl Fn(&T) -> &str,
    updated_of: impl Fn(&T) -> i64,
) -> (Vec<T>, usize, usize) {
    if limit <= 0 {
        return (items, 0, 0);
    }
    let term_idx: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, r)| cap_terminal_status(status_of(r)))
        .map(|(i, _)| i)
        .collect();
    let total = term_idx.len();
    if total as i64 <= limit {
        return (items, total, total);
    }
    let mut by_updated = term_idx.clone();
    by_updated.sort_by(|a, b| updated_of(&items[*b]).cmp(&updated_of(&items[*a])));
    let keep: std::collections::HashSet<usize> =
        by_updated.into_iter().take(limit as usize).collect();
    let kept = items
        .into_iter()
        .enumerate()
        .filter(|(i, r)| !cap_terminal_status(status_of(r)) || keep.contains(i))
        .map(|(_, r)| r)
        .collect();
    (kept, total, limit as usize)
}

/// Python `_load_board(done_limit=100)`'s terminal quotas — the SSE board
/// channel's shape (amux-server.py:15825-15860): active items unlimited,
/// `verified` gets its OWN quota of max(done_limit, 300) so the flood of
/// `done` cannot crowd prod-confirmed work out of the UI, and done/discarded
/// share done_limit. Both quotas keep the most recently UPDATED. Discovered
/// live 2026-08-09: ~130 cards were verified in bulk and the Rust SSE push
/// (single lumped 100-cap) showed 9 of them while Python showed 141.
pub fn sse_terminal_quota(items: Vec<IssueRow>, done_limit: usize) -> Vec<IssueRow> {
    terminal_quota_by(items, done_limit, |r| &r.status, |r| r.updated)
}

/// The quota algorithm itself, generic over the two fields it reads — the
/// same split as [`cap_terminal_by`], for the same reason: the light pass in
/// [`list_issues_quota`] must run IDENTICAL logic, not a re-derivation.
/// (AMUX-3503 moved the dashboard's board view from the SSE push onto the
/// fetch path, so the quota had to follow the data or the 2026-08-09
/// bulk-verify incident — 141 verified visible on Python, 9 on Rust —
/// comes back through the front door.)
fn terminal_quota_by<T>(
    items: Vec<T>,
    done_limit: usize,
    status_of: impl Fn(&T) -> &str,
    updated_of: impl Fn(&T) -> i64,
) -> Vec<T> {
    let verified_limit = done_limit.max(300);
    let keep_top =
        |status_match: &dyn Fn(&str) -> bool, limit: usize| -> std::collections::HashSet<usize> {
            let mut idx: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, r)| status_match(&status_of(r).trim().to_lowercase()))
                .map(|(i, _)| i)
                .collect();
            idx.sort_by(|a, b| updated_of(&items[*b]).cmp(&updated_of(&items[*a])));
            idx.into_iter().take(limit).collect()
        };
    let keep_verified = keep_top(&|s: &str| s == "verified", verified_limit);
    let keep_done = keep_top(&|s: &str| matches!(s, "done" | "discarded"), done_limit);
    items
        .into_iter()
        .enumerate()
        .filter(|(i, r)| match status_of(r).trim().to_lowercase().as_str() {
            "verified" => keep_verified.contains(i),
            "done" | "discarded" => keep_done.contains(i),
            _ => true,
        })
        .map(|(_, r)| r)
        .collect()
}

/// Fields for a new card. Everything the Python POST persists (reviewer and
/// depends_on included — accepting a field and dropping it is worse than
/// rejecting it, per the POST handler's own comment).
pub struct NewIssue {
    pub title: String,
    pub desc: String,
    /// RAW status spelling to store (already canonicalized by the API).
    pub status: String,
    pub session: Option<String>,
    pub item_type: String,
    pub creator: String,
    pub owner_type: String,
    pub due: Option<String>,
    pub due_time: Option<String>,
    pub reviewer: Option<String>,
    pub shepherd: Option<String>,
    /// Card-level gate override criteria ([] = none).
    pub gate: Vec<String>,
    pub depends_on: Vec<String>,
    pub tags: Vec<String>,
    /// The typed ask, for a card FILED straight into `needsyou` (AMUX-3929).
    ///
    /// The insert used to omit these three columns entirely, so a create that
    /// supplied a perfectly good ask stored NULL and the card landed in the
    /// untyped population it was trying to stay out of. The create-side gate
    /// that now demands them would otherwise be demanding data it discards,
    /// which is worse than the hole it closes.
    pub ask_type: Option<String>,
    /// The continuation, storable AT CREATION (AMUX-4748).
    ///
    /// EXACTLY THE HOLE THE COMMENT ABOVE DESCRIBES, one field over. The insert
    /// omitted this column, so a create that supplied a perfectly good
    /// `next_action` stored NULL, and the pickup gate then refused the card for
    /// lacking the very thing the caller sent. Measured 2026-09-17: the amux
    /// lane sat idle with 14 eligible todos, every candidate refused for
    /// `next_action` absent. The card filed ABOUT that failure is its own
    /// specimen: AMUX-4748 came back carrying
    /// `ignored_fields: ["acceptance_criteria", "next_action"]`.
    pub next_action: Option<String>,
    /// JSON encoded string or string array, using the same representation as PATCH.
    pub acceptance_criteria: Option<String>,
    pub ask_question: Option<String>,
    pub ask_unblocks: Option<String>,
    pub ask_actor: Option<String>,
    /// WHO the card came from, as a KIND rather than a name: `agent` for a real
    /// create, `capture` for an auto-captured human prompt (AF-367).
    ///
    /// `creator` cannot answer this. `mint_capture_card` stamps `creator: "amux"`
    /// for every captured prompt and the amux LANE stamps the same string for
    /// cards it authors, so 49 of 90 cards carrying that value in one 24h window
    /// belonged to other lanes entirely. `owner_type` does not split them either;
    /// it reads `agent` for both populations.
    ///
    /// `None` writes NULL, which means "predates the discriminator" and NOT a
    /// claim about which population a row belonged to. Nothing is backfilled:
    /// guessing retroactively would manufacture the confident wrong attribution
    /// this field exists to end.
    pub source: Option<String>,
    /// Verified requester when one worker files work for another.
    pub requested_by: Option<String>,
    /// Optional terminal callback target (normally the requester).
    pub callback_session: Option<String>,
    pub callback_prompt: Option<String>,
}

/// The id of an OPEN capture card this session already holds for a byte-identical
/// prompt, if there is one (AF-568).
///
/// This is the cross-path capture dedupe. It reads `issues` rather than
/// `cmd_history` for two reasons that are separate and both load-bearing:
///
/// - `cmd_history` only records the DIRECT delivery. A steering-delivered capture
///   claims the most recent UNCARDED row for its text, so when the direct delivery
///   already carded the only row, the duplicate is minted with no history row at
///   all. Counting history rows therefore undercounts captures, and a guard reading
///   it cannot see the very duplicates it exists to stop.
/// - Every mint writes `issues`, so a third delivery path added later is covered
///   without knowing this function exists.
///
/// NO TIME WINDOW, deliberately. The delay this must tolerate is however long the
/// lane takes to reach a turn boundary, which is unbounded by design; the incident
/// that prompted this ran 16 to 25 minutes. The bound is the card's own LIFECYCLE
/// instead: once the lane has closed or discarded it, an identical prompt is a new
/// task and mints normally.
///
/// `deleted IS NULL` and the terminal-status exclusion are the whole predicate. An
/// ARCHIVED but still-open card counts as present: archiving hides a card from
/// views and autonomy loops, and re-minting one the lane deliberately put away is
/// the noise this is here to prevent.
///
/// KNOWN IMPRECISION, stated rather than hidden: `desc` is the prompt TRUNCATED to
/// `CAPTURE_DESC_CHAR_CAP` chars (2000, AF-716 — raised from the original 300,
/// which cut real reports off mid-sentence with no marker), so two genuinely
/// different prompts sharing that long a prefix compare equal here and the
/// second is suppressed. The cmd_history guard above does not have this edge,
/// because it compares the full text. Accepted because the two cards would be
/// indistinguishable on the board anyway (both descs are the same truncated
/// text), and because the caller logs the SURVIVING card id on every
/// suppression, so a wrongly dropped prompt is a greppable line rather than a
/// missing card nobody can see. If that line ever shows up for prompts that are not
/// duplicates, the fix is to store a full-prompt hash on the card, not a longer
/// desc.
pub fn open_capture_with_desc(
    conn: &Connection,
    session: &str,
    desc: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT id FROM issues \
         WHERE session = ?1 AND source = 'capture' AND \"desc\" = ?2 \
           AND deleted IS NULL \
           AND status NOT IN ('done', 'verified', 'discarded') \
         ORDER BY created DESC LIMIT 1",
        params![session, desc],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

/// Insert a new card, replicating the Python POST exactly: id minted from
/// the shared counter, `pos` = (min non-zero pos in the column) - 1024 (new
/// card at the top of its lane), int timestamps, `notified` 0. Returns the
/// row as stored.
pub fn create_issue(conn: &Connection, new: &NewIssue, now: i64) -> rusqlite::Result<IssueRow> {
    refuse_dependency_write(
        "new card",
        &foreign_dependencies(
            conn,
            &BoardOwner::new(new.session.as_deref()),
            &new.depends_on,
        )?,
    )?;
    let prefix = prefix_from_session(new.session.as_deref().unwrap_or(""));
    let id = next_issue_id(conn, &prefix)?;
    // Needs-you clarity (2026-12-20): every card created in `needsyou` gets the
    // plain head (Decide / Why it is yours / Yes / No / If you do nothing /
    // Act here) and a title that names the decision. One formatter, every filer.
    // ADMISSION (owner, 2026-12-20: needs-you only for money and outbound
    // comms). A card filed into `needsyou` by anyone but the owner whose reason
    // is outside AMUX_BOARD_BLOCK_REASONS goes to its worker as `todo` with
    // the note instead. grep `needs_you_refused_on_create`.
    let mut ins_status = new.status.clone();
    let refused = parse_status(&new.status) == Some(TaskStatus::NeedsYou)
        && !crate::api::needs_you_head::owner_authored(&new.creator)
        && !crate::api::needs_you_head::admitted(new.session.as_deref(), new.ask_type.as_deref(), new.source.as_deref());
    if refused {
        ins_status = "todo".into();
        tracing::info!(card = %id, session = new.session.as_deref().unwrap_or("-"), creator = %new.creator,
            ask_type = new.ask_type.as_deref().unwrap_or("-"), source = new.source.as_deref().unwrap_or("-"),
            verdict = "needs_you_refused_on_create",
            "needs_you_head: not money or an outside send; filed as todo for its worker");
    }
    let (ins_title, ins_desc) = if refused {
        (new.title.clone(), format!("Returned to the worker: {}. {}.\n\n{}", crate::api::needs_you_head::RETURN_NOTE,
            crate::api::needs_you_head::RETURN_LIMIT, new.desc))
    } else if parse_status(&new.status) == Some(TaskStatus::NeedsYou) {
        let p = crate::api::needs_you_head::prepare(&crate::api::needs_you_head::Facts {
            id: &id,
            title: &new.title,
            desc: &new.desc,
            session: new.session.as_deref(),
            ask_type: new.ask_type.as_deref(),
            ask_question: new.ask_question.as_deref(),
            ask_unblocks: new.ask_unblocks.as_deref(),
            source: new.source.as_deref(),
        });
        if p.headed || p.retitled {
            tracing::info!(card = %id, headed = p.headed, retitled = p.retitled,
                verdict = "needs_you_head_on_create", "needs_you_head: head added to a new needs-you card");
        }
        (p.title, p.desc)
    } else {
        (new.title.clone(), new.desc.clone())
    };
    let min_pos: f64 = conn.query_row(
        "SELECT COALESCE(MIN(NULLIF(pos, 0)), 0) FROM issues WHERE status = ?1 AND deleted IS NULL",
        params![ins_status],
        |r| r.get(0),
    )?;
    let pos = min_pos - 1024.0;
    let gate_json = if new.gate.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&new.gate).unwrap_or_default())
    };
    let dep_json = if new.depends_on.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&new.depends_on).unwrap_or_default())
    };
    conn.execute(
        "INSERT INTO issues (id, title, \"desc\", status, session, shepherd, type, creator, \
             due, due_time, created, updated, owner_type, pos, gate, reviewer, depends_on, \
             ask_type, ask_question, ask_unblocks, entered_state_at, source, \
             requested_by, callback_session, callback_prompt, callback_state, ask_actor, \
             next_action, acceptance_criteria, \
             notified, pinned, archived, rev, version) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
             ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, 0, 0, 0, 0, 0)",
        params![
            id,
            ins_title,
            ins_desc,
            ins_status,
            new.session.as_deref().filter(|s| !s.is_empty()),
            new.shepherd,
            new.item_type,
            new.creator,
            new.due,
            new.due_time,
            now,
            now,
            new.owner_type,
            pos,
            gate_json,
            new.reviewer,
            dep_json,
            new.ask_type.as_deref().filter(|x| !x.trim().is_empty()),
            new.ask_question.as_deref().filter(|x| !x.trim().is_empty()),
            new.ask_unblocks.as_deref().filter(|x| !x.trim().is_empty()),
            // A new card enters its first status NOW, so this is measured from
            // the start and only PRE-0040 rows carry the honest NULL.
            now,
            new.source.as_deref().filter(|x| !x.trim().is_empty()),
            new.requested_by.as_deref().filter(|x| !x.trim().is_empty()),
            new.callback_session
                .as_deref()
                .filter(|x| !x.trim().is_empty()),
            new.callback_prompt
                .as_deref()
                .filter(|x| !x.trim().is_empty()),
            new.callback_session.as_ref().map(|_| "armed"),
            new.ask_actor.as_deref().filter(|x| !x.trim().is_empty()),
            new.next_action.as_deref().filter(|x| !x.trim().is_empty()),
            new.acceptance_criteria,
        ],
    )?;
    for tag in &new.tags {
        conn.execute(
            "INSERT OR IGNORE INTO issue_tags (issue_id, tag, added_at) VALUES (?1, ?2, ?3)",
            params![id, tag, now],
        )?;
    }
    // A card FILED straight into `needsyou` needs the tag too. The PATCH path
    // syncs on the status TRANSITION, which a create never produces — so the
    // sync's own blind spot was the one case that never gets a second chance:
    // a card created blocked-on-a-human and never touched again. Caught by
    // running the shipped path rather than the transition I had in mind; 1 of
    // the 23 cards in the live census got there this way.
    if parse_status(&ins_status) == Some(TaskStatus::NeedsYou) {
        add_needs_you_tag(conn, &id, now)?;
    }
    Ok(get_issue(conn, &id)?.expect("row just inserted"))
}

/// SOFT-delete a card: stamp `deleted` so every query in this module (all of
/// which filter `deleted IS NULL`) stops returning it. Python's DELETE
/// /api/board/{id} does exactly this, and the row stays for forensics.
/// Returns false when the id does not resolve to a live row.
///
/// This is the one write that legitimately touches `deleted` — [`save_patched`]
/// deliberately excludes it (see its note), which is why the delete path needs
/// its own statement rather than a patched row.
pub fn soft_delete(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    let now = Utc::now().timestamp();
    let n = conn.execute(
        "UPDATE issues SET deleted = ?2, updated = ?2 WHERE id = ?1 AND deleted IS NULL",
        params![id, now],
    )?;
    Ok(n > 0)
}

/// The inverse of `soft_delete` (AF-922). Before this existed, a mistaken
/// DELETE on any card had no sanctioned recovery path at all -- `deleted` is
/// the one column `save_patched` deliberately never touches (see its own
/// note), and no other write in this module clears it, so the only way back
/// was a raw SQL UPDATE against the live database. Same shape as
/// `unarchive` clearing `archived`.
///
/// Returns false when the id does not resolve to a currently-deleted row
/// (already live, or never existed -- the caller distinguishes those with
/// [`issue_exists_including_deleted`] before calling this).
pub fn undelete(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    let now = Utc::now().timestamp();
    let n = conn.execute(
        "UPDATE issues SET deleted = NULL, updated = ?2 WHERE id = ?1 AND deleted IS NOT NULL",
        params![id, now],
    )?;
    Ok(n > 0)
}

/// Whether `id` exists at all, deleted or not. The ONE sanctioned exception
/// to this module's own invariant ("`deleted IS NULL` is filtered in every
/// query") -- undelete needs to tell "never existed" apart from "exists but
/// was never deleted", which every other query in this file answers
/// identically (not found) because they were never asked to distinguish them.
pub fn issue_exists_including_deleted(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM issues WHERE id = ?1",
            params![id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Write back a patched row. Only columns this API models are touched —
/// `creator`, `created`, `notified`, `gcal_event_id` and `deleted` are
/// deliberately NOT in the SET list so a Rust write can never corrupt a
/// Python-owned column it does not understand (Phase 11 rollback safety).
/// The caller is responsible for having bumped `rev`, `version` and
/// `updated` on the struct (writes bump rev AND version).
/// The statuses that mean a card is closed. One list, used by the write rule
/// and by migration 0031's backfill, so the two cannot disagree about what
/// "closed" means.
pub const TERMINAL_STATUSES: [&str; 3] = ["done", "verified", "discarded"];

/// Reads a column that is supposed to hold a JSON-encoded value (currently
/// `acceptance_criteria`) without silently turning real content into `null`
/// when it isn't valid JSON (AF-711).
///
/// The prior form of every caller was `.and_then(|s| serde_json::from_str(s)
/// .ok())`, which reports EXACTLY the same `null` for "column is empty" and
/// "column holds real text that failed to parse" — the second case is a
/// caller having stored a plain string (a genuinely reasonable value for a
/// text field to hold) with no way to know their content is now invisible
/// everywhere the row is read. A parse failure returns the raw string
/// instead: still visible, even if not structured the way a `board decompose`-
/// written array would be.
pub fn parse_json_or_raw_string(s: Option<&str>) -> serde_json::Value {
    match s {
        None => serde_json::Value::Null,
        Some("") => serde_json::Value::Null,
        Some(s) => {
            serde_json::from_str(s).unwrap_or_else(|_| serde_json::Value::String(s.to_string()))
        }
    }
}

pub fn is_terminal_status(s: &str) -> bool {
    TERMINAL_STATUSES.contains(&s)
}

/// Seconds a fresh lease is granted for before it expires (RR-0052). Short
/// enough to free a crashed worker's slot fast, long enough to survive a slow
/// turn. The holder's activity advances the heartbeat, pushing the expiry out.
/// `AMUX_LEASE_TTL_S` overrides (default 1800 = 30 min).
pub fn lease_ttl_s() -> i64 {
    std::env::var("AMUX_LEASE_TTL_S")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1800)
}

/// Whether the PATCH door REFUSES a transition from a non-holder (RR-0052).
/// Default OFF during rollout: leases are still written and the reaper still
/// runs, but a cross-lane transition is only LOGGED ("would refuse"), not
/// refused, so the would-refuse rate can be watched before enforcement flips on.
/// `AMUX_LEASE_ENFORCE=1` turns hard refusal on.
pub fn lease_enforcement_enabled() -> bool {
    matches!(
        std::env::var("AMUX_LEASE_ENFORCE").ok().as_deref(),
        Some("1") | Some("true") | Some("on")
    )
}

/// Minimum seconds between two heartbeat writes for the same held card.
///
/// Every UPDATE on `issues` fires `search_issues_au`, which rewrites the card's
/// whole search document (desc + log). The report hook fires on EVERY tool
/// call, so an unthrottled heartbeat would reindex a busy lane's card several
/// times a second. 60s against a 1800s TTL loses nothing a reaper can see.
pub const LEASE_HEARTBEAT_MIN_GAP_S: i64 = 60;

/// Heartbeat writes that actually moved a lease forward, process-lifetime.
/// Published by `/api/debug/board-drive` beside the reaper's counts: leases
/// being granted while this stays at 0 means the heartbeat path is broken and
/// every busy holder is about to be reaped (the RR-0052 slice-2 bug, where the
/// reaper's liveness events were never written by anything).
pub static LEASE_HEARTBEATS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// RR-0052 heartbeat: the holder lane is alive, so push out the expiry of every
/// `doing` card it holds. Called from the worker self-report path, which is the
/// one signal that comes FROM the worker process (a delivered message comes from
/// the server, and proves nothing about the receiver).
///
/// Deliberately a raw UPDATE of the lease columns only: `updated` and `version`
/// are untouched, so a heartbeat never reads as a card edit, never bumps rot
/// clocks, and never races a real PATCH on the version check.
pub fn refresh_lease_heartbeat(
    conn: &Connection,
    holder: &str,
    now: i64,
) -> rusqlite::Result<usize> {
    let holder = holder.trim();
    if holder.is_empty() {
        return Ok(0);
    }
    let n = conn.execute(
        "UPDATE issues SET lease_heartbeat_at = ?2, lease_expires_at = ?2 + ?3 \
         WHERE status = 'doing' AND lease_expires_at IS NOT NULL AND lease_owner = ?1 \
           AND deleted IS NULL AND COALESCE(lease_heartbeat_at, 0) <= ?2 - ?4",
        params![holder, now, lease_ttl_s(), LEASE_HEARTBEAT_MIN_GAP_S],
    )?;
    if n > 0 {
        LEASE_HEARTBEATS.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(n)
}

/// Board leases as the expiry reaper sees them (`reclaim_expired_leases`): a
/// live, non-archived card in `doing` with a holder and an expiry. `live` have
/// not expired at `now`; `expired` have and wait for the reaper.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct BoardLeaseCounts {
    pub live: usize,
    pub expired: usize,
}

/// Count [`BoardLeaseCounts`] at `now` (unix seconds). This is the lease count
/// FleetProgress and /api/metrics report: the board's `issues.lease_*` columns
/// are where leases live (primitive integrity audit 2026-11-26, P0), and the
/// orchestrator's own `_amux_leases` is always empty.
pub fn board_lease_counts(conn: &Connection, now: i64) -> rusqlite::Result<BoardLeaseCounts> {
    conn.query_row(
        "SELECT COALESCE(SUM(lease_expires_at >= ?1), 0), COALESCE(SUM(lease_expires_at < ?1), 0) \
         FROM issues WHERE status = 'doing' AND lease_owner IS NOT NULL AND TRIM(lease_owner) != '' \
           AND lease_expires_at IS NOT NULL AND deleted IS NULL AND COALESCE(archived, 0) = 0",
        params![now],
        |r| {
            Ok(BoardLeaseCounts {
                live: r.get::<_, i64>(0)?.max(0) as usize,
                expired: r.get::<_, i64>(1)?.max(0) as usize,
            })
        },
    )
}

/// Release every lease held by `holder`, and say how many (AMUX-4954).
///
/// A DELETED WORKER MUST STOP BEING A HOLDER. Measured 2026-09-20: after DELETE
/// returned 200 for three fan-out workers, moving their cards was refused
/// `lease_held`, naming a holder that no longer existed, with ~30 minutes left
/// to run. The refusal is correct and is not what this changes; the defect is
/// that deletion left behind a holder that can never heartbeat again.
///
/// The expiry reaper does not cover it: that only scans leases where
/// `expires_at < now`, so it waits out the same window.
///
/// Releases the LEASE ONLY, leaving `status` alone. The reaper reclaims to
/// `todo` because nobody is coming back for the card; a delete is usually
/// someone cleaning up who is about to move these cards themselves, and
/// relocating them mid-cleanup would fight that.
///
/// The generation bump is the stale-resume guard the reaper's own
/// `lease_generation = ?` condition relies on: an in-flight operation from the
/// dead holder must not be able to act as if it still held the lease.
pub fn release_leases_for_holder(conn: &Connection, holder: &str) -> rusqlite::Result<usize> {
    let holder = holder.trim();
    if holder.is_empty() {
        return Ok(0);
    }
    conn.execute(
        "UPDATE issues SET lease_owner = NULL, lease_acquired_at = NULL, \
                lease_heartbeat_at = NULL, lease_expires_at = NULL, \
                lease_generation = lease_generation + 1 \
         WHERE lease_owner = ?1 AND deleted IS NULL",
        params![holder],
    )
}

/// A completed dependency must satisfy its type's real completion boundary.
/// Code/ops/blockers need verification; docs and chores finish at done. Missing
/// and discarded tasks are not proof that a required dependency was resolved.
/// Readiness, promotion and completion callbacks share this predicate.
pub fn dependency_is_resolved(status: &str, item_type: &str) -> bool {
    matches!(parse_status(status), Some(TaskStatus::Verified))
        || (matches!(parse_status(status), Some(TaskStatus::Done))
            && !amux_core::board::verified_is_meaningful(core_item_type(item_type)))
}

/// Whether an execution lane can retire this assignment. Failed terminal
/// outcomes stop execution but must never satisfy a dependent task's gate.
pub fn execution_is_terminal(status: &str, item_type: &str) -> bool {
    parse_status(status).is_some_and(|s| s.is_terminal())
        || dependency_is_resolved(status, item_type)
}

pub fn dependency_resolved(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    let state = conn
        .query_row(
            "SELECT status, type FROM issues WHERE id=?1 AND deleted IS NULL",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            },
        )
        .optional()?;
    Ok(state.is_some_and(|(status, item_type)| dependency_is_resolved(&status, &item_type)))
}

/// Keep the durable terminal outcome compact enough for the board list/detail
/// payload while leaving the complete evidence and append-only log untouched.
/// This is deliberately mechanical: the board records what was written, it
/// does not ask a provider to reinterpret its own output.
fn compact_terminal_text(text: &str, limit: usize) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= limit {
        compact
    } else {
        let mut truncated = compact
            .chars()
            .take(limit.saturating_sub(1))
            .collect::<String>();
        truncated.push('…');
        truncated
    }
}

fn terminal_action_digest(log: Option<&str>) -> (usize, String) {
    let mut count = 0;
    let mut latest = None;
    for line in log.unwrap_or_default().lines() {
        let body = line
            .strip_prefix('`')
            .and_then(|rest| rest.find('`').map(|end| &rest[end + 1..]))
            .unwrap_or(line)
            .trim();
        if body.is_empty() || body.starts_with("authz:") {
            continue;
        }
        count += 1;
        latest = Some(compact_terminal_text(body, 240));
    }
    (count, latest.unwrap_or_else(|| "none recorded".into()))
}

/// Build the one terminal summary that both the API and dashboard can render.
/// The card this one was FOLDED into, if it was.
///
/// `api::board` writes `capture folded into <ID>` when an auto-captured prompt
/// is turned into real work, so this is a server-authored line, not free text
/// a lane happened to phrase that way.
///
/// It exists because a fold and a drop are opposite outcomes that the terminal
/// summary rendered identically. Reported 2026-09-08 by mixpeek-frustrations
/// and independently by mixpeek-cicd, five instances across two lanes in one
/// session. Their specimen:
///
///   [task callback MS-1369] ... closed the request without resolving the
///   dependency. State: discarded. Outcome: Final outcome: discarded (from
///   doing). Recorded terminal outcome: not supplied. Actions: 2 recorded;
///   latest: capture folded into MS-1370. Tests/deployment/live evidence: not
///   recorded. Linked assets: none recorded.
///
/// Every clause is true and the sum is false: MS-1369 was a capture shell
/// folded into MS-1370..MS-1375, six real cards with real content. The reader
/// has to open the board to tell that from a request dropped on the floor, and
/// the routing lane is told a peer abandoned their work. Both reporters chased
/// it; one of them chased it twice.
///
/// The discriminator was already IN the payload, on the Actions line. This
/// reads it instead of printing it beside a contradicting summary.
pub fn folded_into(log: Option<&str>) -> Option<String> {
    folded_into_detail(log).map(|(id, _inferred)| id)
}

/// A CAPTURE SHELL: amux minted this card from an inbound prompt, and nobody
/// turned it into a unit of work.
///
/// The predicate is `creator='amux'` plus the `**Prompt:**` desc marker, which
/// is the same pair the fold query, the dispatch filters and board-drive already
/// use inline in four places. Named here because AF-634 needs it in prose rather
/// than in SQL. [`capture_is_delegated_ask`] then carves out the one captured
/// shape that IS a unit of work, and says why.
///
/// AF-634 (ts-gke, 19 cards and at least 21 notifications in one night): when a
/// recipient correctly discards one of these, the terminal callback fires AT THE
/// SENDER saying the recipient "closed the request without resolving the
/// dependency", with "evidence: not recorded" and "assets: none recorded". Every
/// clause is true of a capture shell and all of them are misleading about it:
/// there was no request, no dependency and nothing owed. ts-gke nearly
/// enumerated all 19 before recognising the shape, and a lane that trusts the
/// text re-sends its finding or escalates to the owner.
///
/// This does NOT silence the callback. Whether a capture should notify its
/// sender at all is ts-gke's option 1 or 2 and is not one lane's call; this is
/// their option 3, which changes only what the sentence says.
pub fn is_capture_shell(row: &IssueRow) -> bool {
    row.creator == "amux"
        && row.desc.trim_start().starts_with("**Prompt:**")
        && !capture_is_delegated_ask(&row.desc)
        && !has_execution_details(row)
}

/// Raw provenance can remain in the description after intake. Execution is
/// structured when both the next action and at least one textual gate exist.
pub fn has_execution_details(row: &IssueRow) -> bool {
    row.next_action.as_deref().is_some_and(|s| !s.trim().is_empty())
        && row.acceptance_criteria.as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .is_some_and(|value| match value {
                // The public board API accepts both text and string arrays.
                // Recognizing only arrays sent legitimate structured work back
                // to intake while the board correctly displayed its criteria.
                serde_json::Value::String(text) => {
                    let present = !text.trim().is_empty();
                    if present && row.creator == "amux" && row.desc.trim_start().starts_with("**Prompt:**")
                        && crate::log_dedupe::first_this_bucket(
                            &format!("text-criteria:{}", row.id),
                            crate::log_dedupe::hour_bucket(chrono::Utc::now().timestamp() as f64)) {
                        tracing::info!(card = %row.id, measured=true, n_considered=1,
                            verdict="text_criteria_recognized", "structured captured work uses supported textual acceptance criteria");
                    }
                    present
                },
                serde_json::Value::Array(items) => items.iter().any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())),
                _ => false,
            })
}

fn execution_details_sql() -> String {
    // CASE prevents json_each from evaluating corrupt legacy JSON.
    let whitespace = "char(9)||char(10)||char(11)||char(12)||char(13)||' '||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)";
    format!(
        "(length(trim(COALESCE(i.next_action,''), {whitespace})) > 0 AND \
        CASE WHEN json_valid(i.acceptance_criteria) THEN \
          CASE json_type(i.acceptance_criteria) \
          WHEN 'text' THEN length(trim(json_extract(i.acceptance_criteria,'$'), {whitespace})) > 0 \
          WHEN 'array' THEN EXISTS(\
            SELECT 1 FROM json_each(i.acceptance_criteria) c WHERE c.type='text' \
            AND length(trim(c.value, {whitespace})) > 0) ELSE 0 END ELSE 0 END)"
    )
}

/// A captured message whose FIRST LINE opens with `ASK` and names a board id is
/// a delegation, so it is a request rather than a shell (AMUX-4677).
///
/// Reported by mixpeek-finances with a receipt. MG-1786's prompt begins
/// `ASK (owner, resumed you for this): pick up MF-1165`, mixpeek-general picked
/// MF-1165 up and discarded the duplicate envelope, and the terminal callback
/// told the sender "Nothing was requested of this lane and nothing is owed".
/// [`terminal_summary`] asserts that sentence for every discarded shell and has
/// no input capable of contradicting it. The sender read it as their hand-off being
/// dropped. It also matters before the discard: a shell occupies no WIP slot and
/// `drainable_backlog_rows` never dispatches one, so a delegation that lands in
/// backlog as a shell sits there.
///
/// `amux board request <lane> <title>` parks the card on the SENDER's board
/// (AMUX-4653), so a message is the fallback path for handing work over, and
/// this is the most explicit form that message can take.
///
/// Deliberately narrow, because the risk is turning every message containing the
/// word "ask" into a request: uppercase `ASK` at the start of the FIRST LINE of
/// the prompt, plus a board id LATER on that same line. "let me know if you want
/// me to ask about MS-1496" fails on both counts.
///
/// The board id test is two adjacent uppercase letters, a hyphen and a digit,
/// which is looser than [`contains_card_ref`]'s tokenizer and deliberately so:
/// this rule has a SQL mirror in [`capture_shell_sql`] and every clause here has
/// to be one GLOB can express exactly. It does not check that the id names a row
/// that exists: both this and the mirror answer from the row alone, and an
/// `EXISTS` subquery per row over a 12k-row board is not a predicate you
/// interpolate into a dispatch query. A well-formed id that names nothing keeps
/// one extra card, which is the recoverable direction.
pub fn capture_is_delegated_ask(desc: &str) -> bool {
    let Some(first) = capture_prompt_first_line(desc) else {
        return false;
    };
    let Some(rest) = first.strip_prefix("ASK") else {
        return false;
    };
    rest.as_bytes().windows(4).any(|w| {
        w[0].is_ascii_uppercase()
            && w[1].is_ascii_uppercase()
            && w[2] == b'-'
            && w[3].is_ascii_digit()
    })
}

/// The first line of a captured prompt, or `None` when `desc` is not a capture
/// envelope.
///
/// Mirrors [`capture_shell_sql`]'s extraction step for step. After the
/// `**Prompt:**` marker it strips SPACES ONLY: SQLite's `ltrim(x, ' ')` cannot
/// strip a newline, and a `trim_start()` here would walk a prompt that begins
/// with a blank line onto line two while the SQL stayed on line one.
fn capture_prompt_first_line(desc: &str) -> Option<&str> {
    let rest = desc
        .trim_start()
        .strip_prefix("**Prompt:**")?
        .trim_start_matches(' ');
    Some(rest.split('\n').next().unwrap_or(rest))
}

/// [`is_capture_shell`] as a SQL predicate, for the queries that select or
/// count board rows without loading them (AMUX-4697).
///
/// ONE definition, interpolated, rather than the same clauses written into each
/// query. Five call sites spelling a predicate by hand is how two of them come
/// to disagree, and the disagreement is invisible until a count and a dispatch
/// list differ by rows nobody can name.
///
/// Expects the `issues` row to be addressable as `i`. `ltrim` mirrors
/// `trim_start`: SQLite's default `ltrim` strips spaces only, so the leading
/// newline that `save_patched` can leave is handled explicitly. The test
/// `the_sql_predicate_and_the_rust_one_select_the_same_rows` runs both over the
/// same fixtures and fails if they ever part company.
///
/// Built rather than written as a const so the first-line extraction appears
/// once here and reads the same as the Rust one. `GLOB` and not `LIKE` for the
/// ask clause: LIKE is case-insensitive over ASCII in SQLite, so `LIKE 'ASK%'`
/// would match "ask me later" and part company with `strip_prefix("ASK")` on the
/// very first message anyone writes in lower case.
pub fn capture_shell_sql() -> String {
    format!(
        "({} AND NOT {} AND NOT {})",
        capture_envelope_sql(),
        capture_delegation_sql(),
        execution_details_sql()
    )
}

/// `creator='amux'` plus the `**Prompt:**` marker: amux minted this row from an
/// inbound prompt, whatever the prompt turned out to say.
pub fn capture_envelope_sql() -> String {
    format!(
        "(i.creator = 'amux' AND {} LIKE '**Prompt:**%')",
        capture_desc_trimmed()
    )
}

/// [`capture_is_delegated_ask`] as SQL. Split out from [`capture_shell_sql`] so
/// the diagnostic that COUNTS delegations and the predicate that EXEMPTS them
/// read the same clause (AMUX-4677).
fn capture_delegation_sql() -> String {
    let prompt = format!("ltrim(substr({}, 12), ' ')", capture_desc_trimmed());
    // Appending a newline makes `instr` always find one, which is the same
    // answer as `split('\n').next()` and needs no CASE.
    let first_line = format!("substr({prompt}, 1, instr({prompt} || char(10), char(10)) - 1)");
    format!("({first_line} GLOB 'ASK*[A-Z][A-Z]-[0-9]*')")
}

/// An envelope that carries a delegation, for callers that want the population
/// the carve-out rescued rather than the one it left behind.
pub fn capture_delegation_row_sql() -> String {
    format!(
        "({} AND {})",
        capture_envelope_sql(),
        capture_delegation_sql()
    )
}

/// `i.desc` with the leading whitespace `trim_start` removes. SQLite's default
/// `ltrim` strips spaces only, so the newline `save_patched` can leave is named.
/// '**Prompt:**' is 11 characters, so the prompt itself starts at offset 12.
fn capture_desc_trimmed() -> String {
    "ltrim(ltrim(i.desc, char(10) || char(13) || char(9)), ' ')".to_string()
}

/// The marker the SERVER appends when it chose the fold target itself.
///
/// AF-616 (mixpeek-frustrations, from a live specimen on this lane's cards):
/// the auto-fold picks its target by TEMPORAL ADJACENCY. It folds a capture
/// into whatever card the lane created next, and nothing compares the two. Their
/// report was captured as AF-613 and folded into AF-615, an unrelated finding
/// this lane happened to card in the same minute, so the trail from the report
/// to its fix runs through a card about something else.
///
/// Until now BOTH fold paths wrote the identical line, so the summary and the
/// task callback said "folded this capture into AF-615" whether a lane ASSERTED
/// the target with `board discard --folded-into` or a SQL query guessed it. That
/// is a claim whose confidence cannot be read off it, and b3db93fd made it
/// worse in the useful direction: a wrong target used to be a quiet link and is
/// now a sentence the reporting lane reads.
///
/// This does NOT change when anything folds. Narrowing the window, or requiring
/// the fold to be asserted, changes every lane's board and is recorded on AF-616
/// as a decision that is not this lane's to take. Labelling the guess as a guess
/// is not that change, and it is what lets a reader tell the two apart today.
pub const FOLD_INFERRED_MARKER: &str = "[inferred]";

/// The card this one was folded into, and whether the SERVER inferred that
/// target rather than a lane declaring it.
///
/// `true` = inferred by adjacency, so the reader should confirm the target
/// actually addresses the capture. Absence of the marker reads as declared,
/// which is the safe direction for the entries written before AF-616: they
/// predate the distinction and most of them were peer folds.
/// The log line a decline writes (board PATCH `declined`), and its reader.
pub const DECLINED_MARKER: &str = "request declined: ";

/// The reason a lane gave for declining a request it received, if it did.
/// Like [`folded_into_detail`], only a line that BEGINS with the marker
/// counts (after the `HH:MM` stamp and a `session: ` prefix), so prose that
/// quotes the marker cannot read as a decline. The last decline wins.
pub fn declined_detail(log: Option<&str>) -> Option<String> {
    log.unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let body = line.trim();
            let body = match body.strip_prefix('`').and_then(|r| r.split_once('`')) {
                Some((_stamp, rest)) => rest.trim_start(),
                None => body,
            };
            let body = match body.split_once(": ") {
                Some((head, rest)) if !head.contains(' ') && rest.starts_with(DECLINED_MARKER) => rest,
                _ => body,
            };
            body.strip_prefix(DECLINED_MARKER).map(|r| r.trim().to_string()).filter(|r| !r.is_empty())
        })
        .next_back()
}

pub fn folded_into_detail(log: Option<&str>) -> Option<(String, bool)> {
    let marker = "capture folded into ";
    log.unwrap_or_default()
        .lines()
        .filter_map(|line| {
            // THE MARKER MUST BEGIN THE ENTRY, not merely appear in it.
            //
            // The first cut used `rfind`, which matched anywhere on the line,
            // and a live callback caught it within the hour: mixpeek-frustrations
            // wrote an outcome note DISCUSSING this very fix, containing
            //   its own Actions line read "capture folded into AF-615", and ...
            // That note is embedded in the card's STATUS log entry, so the scan
            // matched the quotation and parsed the target as `AF-615"` — the
            // trailing quote survived because it is not sentence punctuation.
            // The callback then read: folded this capture into AF-615". A
            // positional match landing on prose ABOUT the marker is the same
            // self-referential trap `every_send_failure_literal_is_classified`
            // documents against its own docstring.
            //
            // The server writes this as a standalone entry, so requiring it at
            // the start is both tighter and truer to the producer. Entries carry
            // a `HH:MM` backtick stamp and may carry a `session: ` attribution,
            // both of which are stripped before the test.
            let body = line.trim();
            let body = match body.strip_prefix('`').and_then(|r| r.split_once('`')) {
                Some((_stamp, rest)) => rest.trim_start(),
                None => body,
            };
            // `<session>: capture folded into X` — only a prefix with no spaces
            // in it, so a sentence ending in a colon cannot qualify.
            let body = match body.split_once(": ") {
                Some((head, rest)) if !head.contains(' ') && rest.starts_with(marker) => rest,
                _ => body,
            };
            body.strip_prefix(marker)
        })
        .filter_map(|rest| {
            // The marker sits AFTER the id, so the id still parses out of an
            // older entry that has no marker at all.
            //
            // REMOVE IT BEFORE TAKING THE ID, rather than relying on it never
            // being first. A line with the marker and no target parsed the
            // MARKER as the target ("[inferred", the `]` eaten by the
            // punctuation trim below), so a fold naming nothing would have
            // reported a fold into a card called `[inferred`. That is the same
            // class as the `AF-615"` bug this parser already carries a test for.
            let inferred = rest.contains(FOLD_INFERRED_MARKER);
            let rest = rest.replace(FOLD_INFERRED_MARKER, " ");
            rest.split_whitespace()
                .next()
                .map(|id| (id.to_string(), inferred))
        })
        .map(|(id, inferred)| {
            (
                id.trim_end_matches(['.', ',', ';', ')', '"', '\'', ']'])
                    .to_string(),
                inferred,
            )
        })
        .rfind(|(id, _)| !id.is_empty())
}

/// Artifact-registry refs are combined with refs in evidence so a proof link
/// cannot disappear merely because an older producer did not register it.
fn terminal_summary(
    conn: &Connection,
    row: &IssueRow,
    from: &str,
) -> rusqlite::Result<(String, usize)> {
    let (action_count, latest_action) = terminal_action_digest(row.log.as_deref());
    let evidence = compact_terminal_text(row.evidence.as_deref().unwrap_or("not recorded"), 1200);
    // "not supplied" WAS VERY NEARLY A CONSTANT, and a constant cannot disagree
    // with the run, so it read as a measurement to every reader.
    //
    // This clause reads `last_result`, which only `board next --result` writes.
    // The verb a lane closing a card actually uses is `--outcome`, and that goes
    // to `desc_append` and `evidence` (amux:2138, amux:2039). `last_result` is
    // then overwritten by THIS function's own composed summary, which the filter
    // below correctly rejects. So the clause announced "not supplied" almost
    // every time, including directly above an evidence line carrying the very
    // outcome it said was missing.
    //
    // Reported by mixpeek-frustrations 2026-09-08 on MS-1388: mixpeek-studio had
    // done a full prod verification and recorded it, and the callback still led
    // with "closed the request without resolving the dependency ... not supplied
    // ... none recorded". They chased it to the board before they could tell it
    // from a dropped request, for the second time that day.
    //
    // So the clause is now OMITTED when there is nothing to report, rather than
    // asserting a negative the payload contradicts one field over. Saying
    // nothing is the honest form of having nothing to say.
    let recorded_outcome = row
        .last_result
        .as_deref()
        .filter(|summary| !summary.starts_with("Final outcome:"))
        .map(|summary| compact_terminal_text(summary, 600));
    let mut assets = Vec::new();
    let mut seen = HashSet::new();
    for artifact in crate::db::artifact_store::list_for_task(conn, &row.id)? {
        // Insert retired refs into `seen` too: otherwise the same invalid ref
        // can be reintroduced from free-text evidence one loop below and wear
        // a valid-looking state again.
        if !artifact.ref_value.trim().is_empty()
            && seen.insert(artifact.ref_value.clone())
            && !crate::db::artifact_store::is_retired_state(&artifact.state)
        {
            assets.push(artifact.ref_value);
        }
    }
    if let Some(evidence_text) = row.evidence.as_deref() {
        for reference in asset_refs(evidence_text) {
            if seen.insert(reference.clone()) {
                assets.push(reference);
            }
        }
    }
    let linked_assets = if assets.is_empty() {
        "none recorded".to_string()
    } else {
        assets.join(", ")
    };
    // A FOLD IS NOT A DROP, so it does not get the drop's sentence. The four
    // "not supplied / not recorded / none recorded" clauses below are all true
    // of a capture shell and all misleading about it: the work is on the card
    // it was folded into. Say that, and say where.
    if let Some(target) = folded_into(row.log.as_deref()) {
        let tail = if assets.is_empty() {
            String::new()
        } else {
            format!(" Linked assets: {linked_assets}.")
        };
        return Ok((
            format!(
                "Final outcome: folded into {target} (from {from}, recorded {}). \
                 This was a capture shell, not a unit of work: its work, evidence and \
                 assets are on {target}.{tail}",
                row.status
            ),
            assets.len(),
        ));
    }
    // AF-634. A capture shell that was discarded WITHOUT a fold still gets the
    // clause list below, and "Tests/deployment/live evidence: not recorded" plus
    // "Linked assets: none recorded" describe a dropped task and a tidied
    // message equally well. For a message they are true and say nothing, and the
    // reader is its SENDER, who reads them as a report about work.
    if row.status == "discarded" {
        if let Some(why) = declined_detail(row.log.as_deref()) {
            return Ok((
                format!(
                    "Final outcome: declined (from {from}): {}. The request went back \
                     to its sender to own or route.",
                    compact_terminal_text(&why, 600)
                ),
                assets.len(),
            ));
        }
    }
    if is_capture_shell(row) && row.status == "discarded" {
        let tail = if assets.is_empty() {
            String::new()
        } else {
            format!(" Linked assets: {linked_assets}.")
        };
        return Ok((
            format!(
                "Final outcome: discarded (from {from}) as a captured message, not a \
                 unit of work. Nothing was requested of this lane and nothing is \
                 owed.{}{tail}",
                match recorded_outcome {
                    Some(text) => format!(" Recorded reason: {text}."),
                    None => String::new(),
                }
            ),
            assets.len(),
        ));
    }
    let outcome_clause = match recorded_outcome {
        Some(text) => format!(" Recorded terminal outcome: {text}."),
        None => String::new(),
    };
    Ok((
        format!(
            "Final outcome: {} (from {}).{} Actions: {} recorded; latest: {}. Tests/deployment/live evidence: {}. Linked assets: {}.",
            row.status, from, outcome_clause, action_count, latest_action, evidence, linked_assets
        ),
        assets.len(),
    ))
}

/// `closed_at` for the row about to be written (AMUX-3609).
///
/// Lives INSIDE `save_patched` rather than at the nine call sites that change a
/// status, deliberately. A rule spread across nine callers is a rule seven of
/// them will eventually be written without — and ethos rule 6 is explicit that
/// the fix for that shape is to make the honest path the only path, not to
/// write a note asking people to remember.
///
/// It reads the PREVIOUS status from the database, because the transition is
/// what the timestamp is about. The tempting stateless version — "if the status
/// is terminal and `closed_at` is NULL, stamp now" — is wrong in the one case
/// that matters most: almost every closed card on this board predates the
/// column and backfilled to NULL, so the next unrelated `desc` append to a card
/// closed in June would have stamped it closed today. That is a fabricated date
/// wearing the authority of a real one, which is worse than the NULL it
/// replaces.
fn closed_at_for_write(conn: &Connection, row: &IssueRow) -> Option<i64> {
    let prev: Option<String> = conn
        .query_row(
            "SELECT status FROM issues WHERE id = ?1",
            params![row.id],
            |r| r.get(0),
        )
        .ok();
    let was = prev.as_deref().map(is_terminal_status);
    let now_terminal = is_terminal_status(&row.status);
    match (was, now_terminal) {
        // Closing. Stamp the write time the caller already put on `updated`,
        // so a card's close time and its last-touch agree at the moment of
        // closing and diverge only afterwards, which is the whole point.
        (Some(false), true) => Some(row.updated),
        // Reopening. A card that leaves a terminal status is not closed, and
        // leaving a stale timestamp behind would make `closed_at IS NOT NULL`
        // mean "was closed once" while reading like "is closed".
        (Some(true), false) => None,
        // Not a transition across the boundary (including the row not existing
        // yet, where `prev` is None): carry whatever the row holds. This is the
        // arm that protects an old card's NULL from being overwritten by an
        // unrelated edit.
        _ => row.closed_at,
    }
}

/// When this write should say the card entered its status (AMUX-3947).
///
/// Mirrors [`closed_at_for_write`] exactly, including its third arm, because
/// the two answer the same shape of question: read the PREVIOUS status from the
/// row on disk, and stamp only on an actual transition.
///
/// The arm that matters is the last one. An ordinary edit -- a progress note, a
/// desc rewrite, an evidence append -- must NOT move this timestamp, or
/// "in review for 9 days" silently becomes "in review for 0 days" every time
/// somebody touches the card, and the field reports the opposite of the
/// bottleneck it exists to surface.
fn entered_state_at_for_write(conn: &Connection, row: &IssueRow) -> Option<i64> {
    let prev: Option<String> = conn
        .query_row(
            "SELECT status FROM issues WHERE id = ?1",
            params![row.id],
            |r| r.get(0),
        )
        .ok();
    match prev {
        // A real transition: this write is the moment of entry.
        Some(p) if p != row.status => Some(row.updated),
        // Same status: carry whatever is there, INCLUDING None. A card that
        // predates the column keeps its NULL until it actually moves, which is
        // the honest answer and is why nothing was backfilled.
        Some(_) => row.entered_state_at,
        // Row not on disk yet. Carry the caller's value rather than inventing
        // one; `create_issue` stamps it at insert.
        None => row.entered_state_at,
    }
}

pub fn save_patched(conn: &Connection, row: &mut IssueRow) -> rusqlite::Result<usize> {
    validate_dependency_update(conn, row)?;
    // This marker records delivery, not an outside dependency. Once the owner
    // structures the captured request it must become eligible without a second
    // manual PATCH deleting harness-generated text. Preserve all real holds.
    if row.source_ref.as_deref()
        == Some("Already delivered owner follow-up; claim explicitly when switching work")
        && row.creator == "amux"
        && has_execution_details(row)
    {
        row.source_ref = None;
        tracing::info!(card = %row.id, verdict = "capture_intake_completed",
            "structured captured request released its delivery-only hold");
    }
    let dep_json = if row.depends_on.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&row.depends_on).unwrap_or_default())
    };
    // Written back ONTO the row, not merely into the UPDATE. `replay_roundtrip`
    // caught this: the state-event journal snapshots the caller's struct, so a
    // value computed only for the SQL params was absent from the journal and
    // replaying it could no longer reproduce the live row. Anything derived
    // inside this function has to land on the row or the journal quietly stops
    // being a faithful record — which is the one property replay depends on.
    row.closed_at = closed_at_for_write(conn, row);
    row.entered_state_at = entered_state_at_for_write(conn, row);
    // A callback is armed by the request create/edit and becomes an outbox
    // item at the ONE write choke point every status transition uses. This is
    // intentionally not a PATCH-handler side effect: board-drive, epic
    // completion and future transition producers all call save_patched too.
    let previous: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, last_result FROM issues WHERE id = ?1",
            params![row.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let previous_status = previous.as_ref().map(|(status, _)| status.clone());
    let reopened_terminal_summary = previous.as_ref().is_some_and(|(status, summary)| {
        is_terminal_status(status)
            && !is_terminal_status(&row.status)
            && summary
                .as_deref()
                .is_some_and(|text| text.starts_with("Final outcome:"))
    });
    if reopened_terminal_summary {
        // If this same atomic PATCH supplied a current-run result, preserve it.
        // Otherwise clear only the generated terminal projection. The old
        // Final outcome already remains in the append-only card log.
        if row
            .last_result
            .as_deref()
            .is_some_and(|text| text.starts_with("Final outcome:"))
        {
            row.last_result = None;
        }
        let hhmm = chrono::Local::now().format("%H:%M").to_string();
        row.log = Some(append_log(
            row.log.as_deref(),
            &hhmm,
            &format!(
                "STATUS (board): terminal summary retired on reopen to {}; prior Final outcome remains in history; current Work summary {}.",
                row.status,
                if row.last_result.is_some() { "replaced" } else { "reset" }
            ),
        ));
    }
    let terminal_transition = previous_status
        .as_deref()
        .is_some_and(|status| status != row.status && is_terminal_status(&row.status));
    // A card closed before this rule shipped has no authoritative final
    // summary. Repair it on the next durable board write using only its
    // structured evidence, log, and registered assets; this makes the failing
    // ATE-75 specimen recoverable without mutating its relations or source.
    let needs_terminal_summary = terminal_transition
        || (is_terminal_status(&row.status)
            && !row
                .last_result
                .as_deref()
                .is_some_and(|summary| summary.starts_with("Final outcome:")));
    let mut terminal_summary_assets = 0;
    if needs_terminal_summary {
        let from = previous_status.as_deref().unwrap_or("new");
        let (summary, asset_count) = terminal_summary(conn, row, from)?;
        row.last_result = Some(summary.clone());
        let hhmm = chrono::Local::now().format("%H:%M").to_string();
        row.log = Some(append_log(
            row.log.as_deref(),
            &hhmm,
            &format!("STATUS (board): {summary}"),
        ));
        terminal_summary_assets = asset_count;
    }
    if row
        .callback_session
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        && row.callback_state.as_deref() == Some("armed")
    {
        if dependency_is_resolved(&row.status, &row.item_type) || row.status == "discarded" {
            // Done -> verified is an edge between two closed statuses. Checking
            // only non-terminal -> terminal silently lost this completion.
            row.callback_state = Some("pending".into());
            row.callback_error = None;
        } else if row.status == "done" && previous_status.as_deref() != Some("done") {
            tracing::info!(task_id = %row.id, item_type = %row.item_type,
                marker = "dependency_waiting_for_verification", measured = true, n_considered = 1,
                "completion callback held until the dependency is verified");
        }
    }
    let changed = conn.execute(
        "UPDATE issues SET title = ?1, \"desc\" = ?2, status = ?3, session = ?4, due = ?5, \
             due_time = ?6, owner_type = ?7, pinned = ?8, pos = ?9, gate = ?10, shepherd = ?11, \
             type = ?12, archived = ?13, depends_on = ?14, reviewer = ?15, log = ?16, \
             rev = ?17, version = ?18, updated = ?19, source_ref = ?20, last_verified_at = ?21, \
             epic = ?22, closed_at = ?23, evidence = ?24, ask_type = ?25, \
             ask_question = ?26, ask_unblocks = ?27, next_action = ?28, \
             last_result = ?29, unresolved = ?30, entered_state_at = ?31, \
             blocked_on = ?32, acceptance_criteria = ?34, \
             decision_question = ?35, decision_rationale = ?36, \
             decision_supersedes = ?37, waiting_on = ?38, requested_by = ?39, \
             callback_session = ?40, callback_prompt = ?41, callback_state = ?42, \
             callback_message_id = ?43, callback_fired_at = ?44, callback_error = ?45, \
             ask_actor = ?46, lease_owner = ?47, lease_acquired_at = ?48, \
             lease_heartbeat_at = ?49, lease_expires_at = ?50, lease_generation = ?51 \
         WHERE id = ?33 AND deleted IS NULL",
        params![
            row.title,
            row.desc,
            row.status,
            row.session.as_deref().filter(|s| !s.is_empty()),
            row.due,
            row.due_time,
            row.owner_type,
            row.pinned,
            row.pos,
            row.gate,
            row.shepherd,
            row.item_type,
            row.archived,
            dep_json,
            row.reviewer,
            row.log,
            row.rev,
            row.version,
            row.updated,
            row.source_ref,
            row.last_verified_at,
            row.epic,
            row.closed_at,
            row.evidence,
            row.ask_type,
            row.ask_question,
            row.ask_unblocks,
            row.next_action,
            row.last_result,
            row.unresolved,
            row.entered_state_at,
            row.blocked_on,
            row.id,
            row.acceptance_criteria,
            row.decision_question,
            row.decision_rationale,
            row.decision_supersedes,
            row.waiting_on,
            row.requested_by,
            row.callback_session,
            row.callback_prompt,
            row.callback_state,
            row.callback_message_id,
            row.callback_fired_at,
            row.callback_error,
            row.ask_actor,
            row.lease_owner.as_deref().filter(|s| !s.is_empty()),
            row.lease_acquired_at,
            row.lease_heartbeat_at,
            row.lease_expires_at,
            row.lease_generation,
        ],
    )?;
    if needs_terminal_summary && changed == 1 {
        tracing::info!(
            target: "amux::board",
            marker = "terminal_summary_recorded",
            task_id = %row.id,
            from = previous_status.as_deref().unwrap_or("new"),
            to = %row.status,
            artifacts = terminal_summary_assets,
            "board terminal transition recorded a final summary"
        );
    }
    if reopened_terminal_summary && changed == 1 {
        tracing::warn!(
            target: "amux::board",
            marker = "terminal_summary_retired_on_reopen",
            task_id = %row.id,
            from = previous_status.as_deref().unwrap_or("unknown"),
            to = %row.status,
            replacement = row.last_result.is_some(),
            measured = true,
            n_considered = 1,
            "reopened card retired its stale generated terminal summary"
        );
    }
    Ok(changed)
}

/// Replace the tag set (Python PATCH semantics: `tags` is the full new set).
pub fn set_tags(conn: &Connection, id: &str, tags: &[String], now: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM issue_tags WHERE issue_id = ?1", params![id])?;
    for tag in tags {
        conn.execute(
            "INSERT OR IGNORE INTO issue_tags (issue_id, tag, added_at) VALUES (?1, ?2, ?3)",
            params![id, tag, now],
        )?;
    }
    Ok(())
}

/// The canonical "blocked on a human" tag. Every consumer matches it as a
/// PREFIX (`lower(tag) LIKE 'needs:you%'`), so a sub-tagged ask like
/// `needs:you:decision` counts — board_drive's re-nag, its pickup exclusion
/// and its advance-path branch all already use that shape, and the helpers
/// below exist so a fourth caller cannot spell it a fifth way.
pub const NEEDS_YOU_TAG: &str = "needs:you";

/// Does this card carry any `needs:you*` tag?
pub fn has_needs_you_tag(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM issue_tags WHERE issue_id = ?1 \
         AND lower(tag) LIKE 'needs:you%')",
        params![id],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n != 0)
}

/// Stamp `needs:you` unless the card already carries one. Returns whether a
/// row was written.
///
/// `added_at` is the ASK CLOCK: board_drive ages the ask from
/// `MIN(issue_tags.added_at)`, deliberately not from `issues.updated`, because
/// `updated` is last-touch and the cards carrying the most commentary were
/// exactly the ones whose stale-ask check could never fire (AC-178). Stamping
/// at the transition is what makes that clock mean "when the human was asked".
pub fn add_needs_you_tag(conn: &Connection, id: &str, now: i64) -> rusqlite::Result<bool> {
    if has_needs_you_tag(conn, id)? {
        return Ok(false);
    }
    let n = conn.execute(
        "INSERT OR IGNORE INTO issue_tags (issue_id, tag, added_at) VALUES (?1, ?2, ?3)",
        params![id, NEEDS_YOU_TAG, now],
    )?;
    Ok(n > 0)
}

/// Drop every `needs:you*` tag. Returns how many rows went.
pub fn clear_needs_you_tags(conn: &Connection, id: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM issue_tags WHERE issue_id = ?1 AND lower(tag) LIKE 'needs:you%'",
        params![id],
    )
}

/// Would giving `self_id` the dependency set `new_deps` create a cycle?
/// Returns the cycle as SEMANTIC ids for the error message, or `None` when
/// acyclic. Walks only from the proposed dependencies back to self. Stopping at
/// self makes its old outgoing edges irrelevant (PATCH replacement semantics).
pub fn depends_on_cycle(
    conn: &Connection,
    self_id: &str,
    new_deps: &[String],
) -> rusqlite::Result<Option<Vec<String>>> {
    let result = dependency_path(conn, new_deps, self_id)?.map(|path| {
        let mut cycle = vec![self_id.to_string()];
        cycle.extend(path);
        cycle
    });
    if let Some(cycle) = &result {
        tracing::warn!(target: "amux::board", verdict = "dependency_cycle_rejected",
            task_id = self_id, cycle = %cycle.join(" -> "),
            "board graph rejected a cycle in the edited task's dependency closure");
    }
    Ok(result)
}

/// The parent relation is its own DAG: mixing it with depends_on would turn
/// normal parent-waits-for-child execution into a false cycle.
pub fn epic_cycle(
    conn: &Connection,
    self_id: &str,
    parent: &str,
) -> rusqlite::Result<Option<Vec<String>>> {
    let mut graph = amux_core::task_graph::Adjacency::new();
    let mut stmt = conn.prepare(
        "SELECT id,epic FROM issues WHERE deleted IS NULL AND epic IS NOT NULL AND epic != ''",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, parent) = row?;
        graph.entry(id).or_default().insert(parent);
    }
    let result = amux_core::task_graph::path_to(&graph, &[parent.into()], self_id).map(|path| {
        let mut cycle = vec![self_id.into()];
        cycle.extend(path);
        cycle
    });
    if let Some(cycle) = &result {
        tracing::warn!(target: "amux::board", verdict = "lineage_cycle_rejected", task_id = self_id,
            cycle = %cycle.join(" -> "), "board graph rejected cyclic parent lineage");
    }
    Ok(result)
}

/// Find an existing dependency path from any of `starts` to `target`.
///
/// This is the hypothetical-edge companion to [`depends_on_cycle`]. A peer
/// request creates a new child and, in the same transaction, adds
/// `parent -> child`. The child id does not exist until it is minted, so the
/// ordinary replacement check cannot see both new edge sets at once. A cycle
/// can only be introduced when one of the child's declared dependencies
/// already reaches the parent; walking from those starts proves or disproves
/// exactly that condition before either row is written.
///
/// The returned path includes both its starting dependency and `target`.
/// Missing/deleted ids are leaves, matching the board's runtime dependency
/// semantics: a dependency that resolves to no live task cannot block work.
pub fn dependency_path(
    conn: &Connection,
    starts: &[String],
    target: &str,
) -> rusqlite::Result<Option<Vec<String>>> {
    let mut graph = amux_core::task_graph::Adjacency::new();
    let mut stmt = conn.prepare("SELECT id, depends_on FROM issues WHERE deleted IS NULL")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (id, raw) = row?;
        if let Some(raw) = raw.filter(|v| !v.is_empty()) {
            match serde_json::from_str::<Vec<String>>(&raw) {
                Ok(deps) => {
                    graph.insert(id, deps.into_iter().collect());
                }
                Err(error) => {
                    tracing::warn!(target: "amux::board", verdict = "dependency_graph_malformed",
                    task_id = id, %error, "cannot traverse malformed task dependencies; graph verification reports this row")
                }
            }
        }
    }
    Ok(amux_core::task_graph::path_to(&graph, starts, target))
}

#[cfg(test)]
mod tests {
    /// AF-1151: a count is the length of the list it stands in for.
    #[test]
    fn a_count_equals_the_length_of_the_list_under_every_filter() {
        use super::{
            count_issues_capped, list_issues_capped, ArchivedFilter, Connection, Prose,
        };
        let home = tempfile::tempdir().unwrap();
        let _store = crate::db::Store::open(&home.path().join("db")).unwrap();
        let conn = Connection::open(home.path().join("db")).unwrap();
        for (i, (status, session, archived, deleted)) in [
            ("todo", "a", 0, None),
            ("done", "a", 0, None),
            ("done", "b", 0, None),
            ("done", "b", 1, None),
            ("verified", "a", 1, None),
            ("todo", "b", 0, Some(1)),
        ]
        .into_iter()
        .enumerate()
        {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,archived,deleted,created,updated) \
                 VALUES (?1,'t',?2,?3,?4,?5,?6,?6)",
                rusqlite::params![format!("T-{i}"), status, session, archived, deleted, i as i64],
            )
            .unwrap();
        }
        let none: &[String] = &[];
        let done = ["done".to_string()];
        let lane = ["b".to_string()];
        for (st, se) in [(none, none), (&done[..], none), (none, &lane[..])] {
            for archived in [
                ArchivedFilter::All,
                ArchivedFilter::ActiveOnly,
                ArchivedFilter::ArchivedOnly,
            ] {
                for limit in [0, 1, 100] {
                    let list =
                        list_issues_capped(&conn, st, se, archived, limit, Prose::Full).unwrap();
                    let count = count_issues_capped(&conn, st, se, archived, limit).unwrap();
                    assert_eq!(count, list.0.len(), "{st:?} {se:?} {archived:?} {limit}");
                }
            }
        }
    }

    /// AF-1144, AF-1006: both reads must come from the covering index. On the
    /// table they walk every card's desc to reach `status`.
    #[test]
    fn the_tick_and_the_board_selection_never_touch_the_table() {
        let home = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&home.path().join("db")).unwrap();
        let conn = store.read().unwrap();
        for sql in [super::light_rows_sql(0), super::planning_sql()] {
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .flatten()
                .collect::<Vec<_>>()
                .join("; ");
            assert!(plan.contains("COVERING INDEX idx_issues_planning"), "{plan}");
        }
    }

    /// AMUX-4801: the live-work list is DERIVED and SQL-safe.
    ///
    /// The literal it replaced, `NOT IN ('done','verified','discarded')`, was
    /// wrong on `armed`, `quarantined` and on any status outside the enum. The
    /// cells below pin the difference rather than the spelling.
    #[test]
    fn live_work_status_list_is_derived_and_sql_safe() {
        let list = live_work_status_list();
        // DERIVED: every status claiming live work is present, and nothing else.
        for st in amux_core::board::TaskStatus::ALL {
            let quoted = format!("'{}'", db_status_spelling(st));
            assert_eq!(
                list.contains(&quoted),
                st.claims_live_work(),
                "{st:?} membership must follow claims_live_work, got list {list}"
            );
        }
        // The two the old literal got wrong, named so a regression says which.
        assert!(
            !list.contains("'quarantined'"),
            "a quarantined card is parked for the OWNER: {list}"
        );
        assert!(
            !list.contains("'armed'"),
            "an armed card waits for an event and is never auto-picked: {list}"
        );
        assert!(
            list.contains("'todo'") && list.contains("'doing'"),
            "{list}"
        );
        // And `done` is absent here even though it is NOT is_terminal: the two
        // predicates disagree on `done` on purpose, which is the trap this
        // whole card is about.
        assert!(!list.contains("'done'"), "{list}");

        // SQL-SAFE: interpolated, so this must be a comma-separated list of
        // single-quoted lowercase identifiers and nothing else.
        for part in list.split(',') {
            assert!(
                part.starts_with('\'') && part.ends_with('\''),
                "{part:?} in {list}"
            );
            let inner = &part[1..part.len() - 1];
            assert!(
                !inner.is_empty() && inner.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{inner:?} is not a bare identifier, so interpolating it is unsafe"
            );
        }
    }

    use super::*;

    /// AF-332. The probe must catch what `current_rev()` cannot.
    ///
    /// The outage this exists for: `GET /api/board` 500'd for the whole fleet
    /// for ~20 minutes while /health reported store:"ok" the entire time,
    /// because the failure was in ROW MAPPING and the store check only asks
    /// whether the connection answers a revision query. Nothing else amux has
    /// covered it either - no invariant, no autofix detector, and a dashboard
    /// showing an empty board that reads identically to a quiet one.
    ///
    /// So the cell that matters is not "the probe returns Ok on a good DB".
    /// It is "the probe FAILS on a row the mapper cannot decode, in a database
    /// whose connection is perfectly healthy". A `SELECT 1` liveness check
    /// passes that case, which is precisely why it would not have helped.
    #[test]
    fn board_probe_fails_on_a_row_the_mapper_cannot_decode() {
        let conn = crate::db::migrate::test_memdb();
        conn.execute(
            "INSERT INTO issues (id,title,status,created,updated) VALUES ('AF-1','t','todo',1,1)",
            [],
        )
        .unwrap();

        // Healthy baseline: the mapper decodes the row.
        assert_eq!(probe_board_read(&conn).unwrap(), 1, "a good row must map");

        // The CONTROL that makes the cell mean something: the connection is
        // fine and a revision-style query still succeeds. This is the state
        // /health reported as "ok" for 20 minutes.
        assert!(
            conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
                .is_ok(),
            "the connection must be healthy, or this cell proves nothing"
        );

        // Now corrupt a column's TYPE, not the connection. SQLite is
        // dynamically typed, so this is exactly how a schema drift or a bad
        // write reaches the mapper in production.
        conn.execute("UPDATE issues SET created = 'not-an-integer'", [])
            .unwrap();

        assert!(
            probe_board_read(&conn).is_err(),
            "the probe must FAIL on an undecodable row - if it passes here it \
             is a liveness ping wearing a board read's name, and the AF-332 \
             outage recurs invisibly"
        );
        // And the connection is STILL healthy, which is the whole point.
        assert!(
            conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
                .is_ok(),
            "the store check would still say ok here - that is the gap"
        );
    }

    /// `last_verified_at` must read back from BOTH storage shapes.
    ///
    /// The naive fix for the legacy-TEXT crash is `Option<i64>`, and it is
    /// wrong in a way that passes a legacy-only test: rusqlite's `FromSql` is
    /// strict per stored type, so it handles the TEXT rows and breaks every
    /// INTEGER one, which is the majority of installs. `Option<String>` fails
    /// the mirror image. So a cell that only covers the legacy shape is GREEN
    /// against the fix that breaks everyone else, which is why both directions
    /// are here and why the integer cell is not decoration.
    #[test]
    fn last_verified_at_reads_back_from_both_integer_and_legacy_text_storage() {
        let conn = crate::db::migrate::test_memdb();

        // SQLite is dynamically typed: binding an i64 stores INTEGER, binding a
        // &str stores TEXT, in the same column. That is how the legacy rows
        // exist at all, and it is what lets one table hold both here.
        for (id, bind) in [
            ("INT-1", &1787840686i64 as &dyn rusqlite::ToSql),
            ("TXT-1", &"1787840686" as &dyn rusqlite::ToSql),
            ("TXT-2", &" 1787840686 " as &dyn rusqlite::ToSql), // whitespace, trimmed
        ] {
            // title/created/updated are NOT NULL with NO default in the real
            // schema. The hand-rolled fixture this test used to carry declared
            // `title TEXT NOT NULL DEFAULT ''`, so these inserts were valid
            // against a schema that does not exist — the fixture was more
            // PERMISSIVE than production, which is the sharper half of AF-328:
            // drift does not only hide columns, it can hide constraints.
            conn.execute(
                "INSERT INTO issues (id, title, created, updated, last_verified_at) \
                 VALUES (?1, ?1, 0, 0, ?2)",
                params![id, bind],
            )
            .expect("insert");
        }
        // Genuine absence, and the unreadable case that must not be mistaken for it.
        conn.execute(
            "INSERT INTO issues (id, title, created, updated) VALUES ('NUL-1','NUL-1',0,0)",
            [],
        )
        .expect("insert");
        conn.execute(
            "INSERT INTO issues (id, title, created, updated, last_verified_at) \
             VALUES ('BAD-1','BAD-1',0,0,'yesterday')",
            [],
        )
        .expect("insert");

        // FIXTURE GUARD: prove the two storage shapes really are different in
        // the table. Without this, a binding that quietly coerced everything to
        // one type would make the whole test pass for the wrong reason.
        let kinds: Vec<String> = conn
            .prepare("SELECT typeof(last_verified_at) FROM issues ORDER BY id")
            .and_then(|mut st| {
                st.query_map([], |r| r.get::<_, String>(0))
                    .map(|it| it.flatten().collect())
            })
            .expect("typeof");
        assert!(
            kinds.contains(&"integer".to_string()) && kinds.contains(&"text".to_string()),
            "the fixture must actually hold both storage shapes, got {kinds:?}"
        );

        let at = |id: &str| {
            get_issue(&conn, id)
                .expect("read")
                .expect("row")
                .last_verified_at
        };
        // PER-ROW STORAGE, not just "the set holds both shapes" (AF-328).
        //
        // The guard above is satisfied as long as SOME row is text and SOME row
        // is integer, and BAD-1 supplies the text on its own. That let two
        // assertions below claim to exercise the legacy-TEXT arm while their
        // rows were stored as INTEGER: SQLite applies INTEGER affinity on write,
        // so a numeric STRING is converted before it is ever stored, whitespace
        // and all. Asserting each row's own typeof is what makes the label and
        // the fact agree.
        let kind = |id: &str| -> String {
            conn.query_row(
                "SELECT typeof(last_verified_at) FROM issues WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .expect("typeof")
        };
        assert_eq!(kind("INT-1"), "integer");
        assert_eq!(
            kind("TXT-1"),
            "integer",
            "a numeric string is coerced by INTEGER affinity"
        );
        assert_eq!(
            kind("TXT-2"),
            "integer",
            "whitespace does not defeat affinity either"
        );
        assert_eq!(
            kind("BAD-1"),
            "text",
            "only a NON-numeric string survives as text"
        );

        assert_eq!(at("INT-1"), Some(1787840686), "the normal INTEGER case");
        assert_eq!(
            at("TXT-1"),
            Some(1787840686),
            "a numeric string, coerced to INTEGER on write"
        );
        assert_eq!(
            at("TXT-2"),
            Some(1787840686),
            "same, with surrounding whitespace"
        );
        assert_eq!(at("NUL-1"), None, "NULL is genuine absence");
        assert_eq!(
            at("BAD-1"),
            None,
            "unreadable text degrades to None (and warns)"
        );

        // WHAT THIS TEST CANNOT REACH, said out loud rather than left implied.
        // The reader's `Value::Text(s) => s.trim().parse::<i64>()` SUCCESS arm is
        // not reachable through SQL: any text that parses as an integer is
        // converted to one on write, and any text that survives as text does not
        // parse. It guards rows written by something that bypassed affinity.
        // Measured on the live DB 2026-08-30: 1,423 integer, 11,572 null, ZERO
        // text — so the condition is currently hypothetical, and this test
        // covers the failure branch only.
    }

    #[test]
    fn revisit_arrived_reads_only_a_well_formed_date_and_can_fail() {
        // The whole point of the predicate: today and earlier are due.
        assert!(bs_revisit("2026-08-28", "2026-08-29"));
        assert!(bs_revisit("2026-08-29", "2026-08-29"));
        // The future is not due. Without this the drain promotes everything
        // the moment a date is stamped, which is the opposite of the feature.
        assert!(!bs_revisit("2026-08-30", "2026-08-29"));
        assert!(!bs_revisit("2026-12-01", "2026-08-29"));
        // ABSENT IS NOT DUE. 589 of 589 backlog cards had no due date when
        // this shipped; reading None as "" and comparing "" <= today would
        // have promoted the entire fleet backlog into `todo` on the first tick.
        assert!(!revisit_arrived(None, "2026-08-29"));
        assert!(!bs_revisit("", "2026-08-29"));
        assert!(!bs_revisit("   ", "2026-08-29"));
        // UNPARSEABLE IS NOT DUE either — "I could not read this" and "the
        // date arrived" are different answers (ethos rule 4). Every one of
        // these string-compares as <= "2026-08-29" and must still be refused.
        assert!(!bs_revisit("2026-8-29", "2026-08-29"));
        assert!(!bs_revisit("2026/08/28", "2026-08-29"));
        assert!(!bs_revisit("yesterday", "2026-08-29"));
        assert!(!bs_revisit("2026-08-28T09:00", "2026-08-29"));
        assert!(!bs_revisit("20260828", "2026-08-29"));
    }

    fn bs_revisit(due: &str, today: &str) -> bool {
        revisit_arrived(Some(due), today)
    }

    #[test]
    fn revisit_default_applies_to_the_two_undrained_statuses_only() {
        // The two statuses with no gate and no automated exit get a date.
        assert_eq!(default_revisit_days(TaskStatus::Backlog, None), Some(14));
        assert_eq!(default_revisit_days(TaskStatus::NeedsYou, None), Some(3));
        // Every status that HAS a next actor must not be stamped — a `doing`
        // card with a due date would read as a deadline nobody set.
        for st in [
            TaskStatus::Todo,
            TaskStatus::Doing,
            TaskStatus::Review,
            TaskStatus::Done,
            TaskStatus::Verified,
            TaskStatus::Blocked,
            TaskStatus::Discarded,
        ] {
            assert_eq!(
                default_revisit_days(st, None),
                None,
                "{st:?} must not be stamped"
            );
        }
    }

    #[test]
    fn revisit_date_is_the_stored_due_format_and_sorts_against_a_hand_set_one() {
        let d = revisit_date(14);
        assert_eq!(d.len(), 10, "must be YYYY-MM-DD, got {d}");
        // The format must be the one `revisit_arrived` accepts, or the stamp
        // and the reader disagree and nothing ever promotes. Round-trip it
        // through the real predicate rather than a second regex.
        assert!(
            !revisit_arrived(Some(&d), &revisit_date(0)),
            "14d out must not be due today"
        );
        assert!(revisit_arrived(Some(&revisit_date(-1)), &revisit_date(0)));
    }

    #[test]
    fn asset_link_detector_can_fail_and_accepts_real_pointers() {
        // Pure prose with no artifact reference must FAIL (ethos rule 7).
        assert!(!has_asset_link("Fixed it and closed out"));
        assert!(!has_asset_link("addressed the feedback from review"));
        assert!(!has_asset_link(""));
        // Each real pointer shape must PASS.
        assert!(has_asset_link("see https://amux.io/x for details"));
        assert!(has_asset_link("wrote it up in [the doc](docs/x.md)"));
        assert!(has_asset_link("landed in docs/design/connectors.md"));
        assert!(has_asset_link(
            "crates/amux-server/src/api/board.rs updated"
        ));
        assert!(has_asset_link("produced video-moderation-launch.mp4"));
        assert!(has_asset_link("and video-moderation-launch-9x16.mp4"));
        assert!(has_asset_link("shipped as 53a868f"));
        assert!(has_asset_link("closes #106"));
        // A short hex-ish word is not a sha, a bare year is too short.
        assert!(!has_asset_link("the cafe was open in 2026"));
        assert!(!has_asset_link("result-a.txt/result-b.txt"));
        assert!(!has_asset_link("plan.md/result-a.txt/result-b.txt"));
        assert!(asset_refs("[ghost](plan.md/result-a.txt)").is_empty());
        // Command flags and elapsed-time result text are not produced files.
        // Both appeared as clickable, missing artifacts on ATE-37 because the
        // old token parser looked only for a dotted tail.
        assert!(!has_asset_link("--config=e2e/playwright.config.ts"));
        assert!(!has_asset_link("3.0m"));
        assert!(!has_asset_link("finished in 42.7s"));
        assert!(!has_asset_link("processed 1.93M rows"));
        assert_eq!(
            asset_refs("customers/tailspin/.env"),
            vec!["customers/tailspin/.env"],
            "a hidden dotfile is still a produced file"
        );
        assert_eq!(
            asset_refs("customers/.private/result.json"),
            vec!["customers/.private/result.json"],
            "hidden path components must not make a real file ambiguous"
        );

        // The card renderer consumes the SAME parser and must receive every
        // produced asset, not just the first boolean proof that let Done pass.
        assert_eq!(
            asset_refs(
                "wrote [report](docs/report.md), screenshot /tmp/run.png and https://example.test/a; \
                 commit 53a868f, PR #106; report again docs/report.md"
            ),
            vec![
                "docs/report.md",
                "https://example.test/a",
                "/tmp/run.png",
                "53a868f",
                "#106",
            ]
        );

        assert_eq!(
            output_asset_refs("Preserving unrelated sessions_legacy.rs while investigating"),
            Vec::<String>::new(),
            "an input/peer file mention is not a produced output"
        );
        assert_eq!(
            output_asset_refs("Produced result.md and /tmp/screenshot.png"),
            vec!["result.md".to_string(), "/tmp/screenshot.png".to_string()]
        );
    }

    /// ONE ROW WITH A REAL TIMESTAMP MUST NOT TAKE THE WHOLE LIST DOWN.
    ///
    /// The live incident, as a test. `updated` is declared INTEGER; the
    /// queue-disposition job wrote three rows with an f64, and because
    /// rusqlite's FromSql is strict per storage type, `GET /api/board` returned
    /// `Invalid column type Real at index: 6, name: updated` for EVERY session
    /// — 12,959 good rows made unreadable by 3 bad ones.
    ///
    /// The control is the point: the good row must still come back with its
    /// exact value, or a reader that silently zeroed every timestamp would pass
    /// this too.
    /// AMUX-3906. Both INTEGER timestamp columns in the row mapper must go
    /// through the tolerant reader, not just the one that happened to break.
    ///
    /// AF-317 made `updated` tolerant because three queue-disposition rows had
    /// written it as f64, failing GET /api/board fleet-wide on 3 bad cells in
    /// ~13,000 rows. `created` sits at the next index, is declared INTEGER, and
    /// was still read strictly — the identical all-or-nothing hazard, unfired
    /// only because nothing had written a REAL there yet. That is a fix to the
    /// instance rather than to the class.
    ///
    /// Source-level because the failure is a column being ADDED or REVERTED to a
    /// strict read, which no behavioural test over today's data can see: the
    /// hazard needs a REAL in the cell, and a correct database never has one.
    #[test]
    fn every_integer_timestamp_in_the_row_mapper_is_read_tolerantly() {
        let src = include_str!("board_store.rs");
        let start = src
            .find("fn issue_from_row")
            .expect("the row mapper exists");
        let body = &src[start..start + 4000];
        for field in ["created", "updated"] {
            let line = body
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{field}:")))
                .unwrap_or_else(|| panic!("`{field}` is read in issue_from_row"));
            assert!(
                line.contains("ts_i64("),
                "`{field}` is an INTEGER-declared timestamp and must use ts_i64, or one row \
                 holding a REAL fails the entire list read for every session (AF-317 took the \
                 board down fleet-wide over 3 such cells). Got: {line}"
            );
        }
    }

    /// AMUX-4757. Every alias `parse_status` accepts must survive the SQL
    /// status filter, because that filter now decides which rows are read at
    /// all.
    ///
    /// ENUMERATED FROM THE TABLE ITSELF rather than spot-checked. Missing one
    /// spelling here drops rows silently: `list_issues(&["doing"])` would stop
    /// seeing a card stored as `wip`, the Rust filter below would never get the
    /// chance to keep it, and the only symptom would be board-drive quietly
    /// ignoring a lane.
    #[test]
    fn the_sql_status_filter_keeps_every_spelling_the_rust_filter_kept() {
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        // One row per raw spelling the parser accepts, plus an unmodelled
        // operator column, plus a spelling with stray case and whitespace.
        let spellings = [
            "backlog",
            "todo",
            "doing",
            "wip",
            "in_progress",
            "inprogress",
            "review",
            "in_review",
            "inreview",
            "in review",
            "needsyou",
            "needs_you",
            "blocked",
            "done",
            "resolved",
            "complete",
            "completed",
            "closed",
            "verified",
            "discarded",
            "armed",
            "quarantined",
            "some-operator-column",
            "  DoInG  ",
        ];
        for (i, sp) in spellings.iter().enumerate() {
            conn.execute(
                "INSERT INTO issues (id, title, status, type, created, updated)
                 VALUES (?1, ?2, ?3, 'code', 1760000000, 1760000000)",
                rusqlite::params![format!("S-{i}"), format!("card {i}"), sp],
            )
            .expect("insert");
        }
        // For every canonical status, the SQL-narrowed read must return exactly
        // the rows whose spelling canonicalises to it.
        for canon in [
            "backlog",
            "todo",
            "doing",
            "review",
            "needsyou",
            "blocked",
            "done",
            "verified",
            "discarded",
            "armed",
            "quarantined",
            "some-operator-column",
        ] {
            let got = list_issues(&conn, &[canon.to_string()], &[], ArchivedFilter::ActiveOnly)
                .expect("list");
            let want: Vec<&str> = spellings
                .iter()
                .copied()
                .filter(|sp| {
                    parse_status(sp)
                        .map(|st| db_status_spelling(st).to_string())
                        .unwrap_or_else(|| sp.trim().to_lowercase())
                        == canon
                })
                .collect();
            assert_eq!(
                got.len(),
                want.len(),
                "filter {canon:?} returned {} rows, expected the {} spelling(s) {want:?}",
                got.len(),
                want.len()
            );
        }
        // `doing` specifically: four aliases plus the padded/mixed-case one.
        let doing = list_issues(
            &conn,
            &["doing".to_string()],
            &[],
            ArchivedFilter::ActiveOnly,
        )
        .expect("list");
        assert_eq!(
            doing.len(),
            5,
            "doing must match wip/in_progress/inprogress/  DoInG  too"
        );
        // An empty filter still reads everything.
        let all = list_issues(&conn, &[], &[], ArchivedFilter::ActiveOnly).expect("list");
        assert_eq!(all.len(), spellings.len());

        // A MIXED FILTER, modelled plus unmodelled, which is where a wrong
        // enumeration actually bites and a single-status test cannot see it.
        // With one status in the filter, contributing no spellings leaves the
        // SQL list empty, the narrowing turns itself off and the Rust filter
        // still gets the right answer; with two, the modelled one's aliases
        // narrow the query and the unmodelled one's rows are dropped before
        // Rust ever sees them. Found by mutation: removing the unmodelled arm
        // left the suite green until this leg existed.
        let mixed = list_issues(
            &conn,
            &["todo".to_string(), "some-operator-column".to_string()],
            &[],
            ArchivedFilter::ActiveOnly,
        )
        .expect("list");
        assert_eq!(
            mixed.len(),
            2,
            "a mixed filter must keep BOTH, got {mixed:?}"
        );
        assert!(mixed.iter().any(|r| r.status == "some-operator-column"));
        assert!(mixed.iter().any(|r| r.status == "todo"));
    }

    /// AMUX-4757. `planning_tasks` must produce exactly what
    /// `list_issues` + `to_task` produced, minus the one field it declares it
    /// does not load.
    ///
    /// A DIFFERENTIAL TEST, because the change is an equivalence claim. Writing
    /// expectations by hand against the new projection would pass just as
    /// happily if the narrow column list had quietly dropped `reviewer`,
    /// mis-ordered the rows, or parsed `depends_on` differently — all of which
    /// are one-character mistakes in a 16-column index-addressed query, and all
    /// of which would show up as a planner that silently disagrees with the
    /// board about which cards exist.
    #[test]
    fn the_planning_projection_matches_the_full_read_except_for_the_desc_it_declares() {
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        let add = |id: &str,
                   status: &str,
                   session: Option<&str>,
                   archived: i64,
                   pinned: i64,
                   pos: f64,
                   deps: &str,
                   reviewer: Option<&str>| {
            conn.execute(
                "INSERT INTO issues (id, title, \"desc\", status, session, creator, created,
                    updated, type, archived, pinned, pos, depends_on, reviewer, version,
                    lease_owner)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                rusqlite::params![
                    id,
                    format!("title of {id}"),
                    format!("a long description for {id}"),
                    status,
                    session,
                    "someone",
                    1_760_000_000i64,
                    1_760_000_100i64,
                    "code",
                    archived,
                    pinned,
                    pos,
                    deps,
                    reviewer,
                    3i64,
                    if session.is_none() {
                        Some("leaseholder")
                    } else {
                        None
                    },
                ],
            )
            .expect("insert");
        };
        // The shapes that distinguish the two reads: ordering by pinned/pos/
        // updated, an archived row, an unowned row whose worker comes from the
        // LEASE rather than the session, dependencies, tags, and a status the
        // board does not model.
        add(
            "P-1",
            "todo",
            Some("alpha"),
            0,
            0,
            0.0,
            "[\"P-2\"]",
            Some("rev"),
        );
        add("P-2", "done", Some("beta"), 0, 0, 0.0, "", None);
        add("P-3", "todo", None, 0, 1, 0.0, "", None);
        add("P-4", "todo", Some("alpha"), 1, 0, 0.0, "", None);
        add(
            "P-5",
            "some-operator-column",
            Some("beta"),
            0,
            0,
            -5.0,
            "",
            None,
        );
        conn.execute(
            "INSERT INTO issue_tags (issue_id, tag) VALUES ('P-1','urgent')",
            [],
        )
        .expect("tag");

        let full = list_issues(&conn, &[], &[], ArchivedFilter::ActiveOnly).expect("full");
        let narrow = planning_tasks(&conn, ArchivedFilter::ActiveOnly).expect("narrow");
        assert_eq!(full.len(), narrow.len(), "row counts differ");
        assert!(!full.is_empty());

        for (row, planned) in full.iter().zip(narrow.iter()) {
            let mut expected = row.to_task().expect("to_task");
            // The ONE declared difference. Asserted explicitly rather than
            // skipped, so a future change that starts loading desc here is a
            // failure rather than a silent cost.
            assert!(
                !expected.desc.is_empty(),
                "fixture must have a desc to omit"
            );
            assert_eq!(planned.task.desc, "", "planning_tasks must not load desc");
            expected.desc = String::new();
            // SERIALISED, not field-by-field. A hand-written comparison only
            // covers the fields someone remembered; this covers every field
            // Task has, including any added later.
            assert_eq!(
                serde_json::to_value(&expected).expect("expected"),
                serde_json::to_value(&planned.task).expect("planned"),
                "task mismatch for {}",
                row.id
            );
            assert_eq!(planned.raw_status, row.status, "raw status for {}", row.id);
            assert_eq!(planned.session, row.session, "session for {}", row.id);
        }
        // The unmodelled column still reaches the caller by its raw spelling,
        // which is what the orchestrator's warning prints.
        assert!(narrow
            .iter()
            .any(|p| p.raw_status == "some-operator-column"));
        // And the archived row is excluded by both.
        assert!(!narrow.iter().any(|p| p.task.id == internal_id("P-4")));
    }

    /// FleetProgress counts leases where the board keeps them (audit P0).
    #[test]
    fn board_lease_counts_split_live_from_expired_and_skip_cards_nobody_holds() {
        let conn = crate::db::migrate::test_memdb();
        conn.execute_batch(
            "INSERT INTO issues (id,title,created,updated,status,lease_owner,lease_expires_at,deleted,archived)
             VALUES ('L-1','live',1,1,'doing','w1',2000,NULL,0),
                    ('L-2','live at the edge',1,1,'doing','w2',1000,NULL,0),
                    ('E-1','expired',1,1,'doing','w1',999,NULL,0),
                    ('X-1','done keeps a stale lease',1,1,'done','w1',2000,NULL,0),
                    ('X-2','deleted',1,1,'doing','w1',2000,1,0),
                    ('X-3','archived',1,1,'doing','w1',2000,NULL,1),
                    ('X-4','no holder',1,1,'doing','  ',2000,NULL,0),
                    ('X-5','no expiry',1,1,'doing','w1',NULL,NULL,0);",
        )
        .unwrap();
        assert_eq!(board_lease_counts(&conn, 1000).unwrap(), BoardLeaseCounts { live: 2, expired: 1 });
    }

    /// AMUX-4954. A deleted worker must stop being a lease holder.
    #[test]
    fn releasing_a_holders_leases_frees_only_its_own_cards_and_bumps_the_generation() {
        // THE REAL MIGRATION CHAIN, not a hand-rolled table. My first version
        // declared its own `issues`, which `tests/schema_fixtures.rs` exists to
        // forbid — and it caught it in CI after my local `--lib` runs did not,
        // because that guard is an integration test. A fixture that invents the
        // schema silently falls behind the moment a migration adds a column.
        let conn = crate::db::migrate::test_memdb();
        conn.execute_batch(
            "INSERT INTO issues (id,title,created,updated,status,lease_owner,\
                                 lease_acquired_at,lease_heartbeat_at,lease_expires_at,\
                                 lease_generation,deleted)
             VALUES ('A-1','a',1,1,'doing','gone-worker',10,20,9999,3,NULL),
                    ('A-2','b',1,1,'doing','gone-worker',10,20,9999,0,NULL),
                    ('B-1','c',1,1,'doing','live-worker',10,20,9999,1,NULL),
                    ('C-1','d',1,1,'doing','gone-worker',10,20,9999,0,1);",
        )
        .unwrap();

        assert_eq!(release_leases_for_holder(&conn, "gone-worker").unwrap(), 2);

        let freed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM issues WHERE lease_owner IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(freed, 2, "both of the dead worker's live cards are free");

        // EVERY lease field goes, not just the owner: an expires_at left behind
        // still reads as a live lease to anything that checks it.
        let leftovers: i64 = conn.query_row(
            "SELECT COUNT(*) FROM issues WHERE id IN ('A-1','A-2') AND (lease_acquired_at IS NOT NULL \
             OR lease_heartbeat_at IS NOT NULL OR lease_expires_at IS NOT NULL)",
            [], |r| r.get(0)).unwrap();
        assert_eq!(leftovers, 0);

        // The generation bump is the reaper's stale-resume guard.
        let gen: i64 = conn
            .query_row(
                "SELECT lease_generation FROM issues WHERE id='A-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            gen, 4,
            "generation must advance so a dead holder cannot resume"
        );

        // THE CONTROLS. A release that freed everything would satisfy the count
        // above, and this is the half that would strand a live worker mid-work.
        let other: String = conn
            .query_row("SELECT lease_owner FROM issues WHERE id='B-1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            other, "live-worker",
            "another lane's lease must be untouched"
        );
        let deleted_row: String = conn
            .query_row("SELECT lease_owner FROM issues WHERE id='C-1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            deleted_row, "gone-worker",
            "a deleted card is not part of the live board"
        );

        // An empty holder must not free the whole board.
        assert_eq!(release_leases_for_holder(&conn, "   ").unwrap(), 0);
        assert_eq!(release_leases_for_holder(&conn, "").unwrap(), 0);
    }

    #[test]
    fn a_single_real_timestamp_does_not_fail_the_whole_list_read() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE issues (id TEXT PRIMARY KEY, status TEXT, session TEXT,
                archived INTEGER DEFAULT 0, pinned INTEGER DEFAULT 0, pos REAL DEFAULT 0,
                updated INTEGER, deleted INTEGER);",
        )
        .unwrap();
        // SQLite is dynamically typed, so this stores a REAL in an INTEGER column
        // exactly as the job did.
        conn.execute(
            "INSERT INTO issues VALUES ('A-1','todo','x',0,0,0,?1,NULL)",
            [1788076327.487f64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issues VALUES ('A-2','todo','x',0,0,0,?1,NULL)",
            [1788076327i64],
        )
        .unwrap();

        let mut st = conn
            .prepare("SELECT id, status, session, archived, pinned, pos, updated FROM issues ORDER BY id")
            .unwrap();
        let rows: Vec<(String, i64)> = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, ts_i64(r, 6)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("a REAL in an INTEGER column must not fail the read");
        assert_eq!(rows.len(), 2, "both rows must come back");
        assert_eq!(
            rows[0].1, 1788076327,
            "the REAL row truncates to its second"
        );
        // CONTROL: the correct row is unchanged, so a reader that zeroed
        // everything would fail here rather than pass.
        assert_eq!(rows[1].1, 1788076327, "the INTEGER row must be exact");

        // And the strict read is what USED to happen — pinned so the test is
        // known to be exercising the real hazard and not a hypothetical one.
        let mut st = conn
            .prepare("SELECT updated FROM issues WHERE id='A-1'")
            .unwrap();
        assert!(
            st.query_row([], |r| r.get::<_, i64>(0)).is_err(),
            "if a strict i64 read of this cell succeeds, the fixture no longer reproduces the bug"
        );
    }

    /// THE GAP THIS CARD IS ABOUT, pinned so it cannot be argued away.
    ///
    /// Every accepting case in the test above pairs a path with an outcome verb
    /// ("landed in", "updated", "shipped as"), which reads as though the check
    /// requires one. It does not: it looks for a path-shaped token anywhere in
    /// the text, so the card's own PROBLEM STATEMENT satisfies it. Measured on
    /// the live board 2026-08-29: 843 of 1372 open cards (61%) passed this gate
    /// on their filed text with no work done.
    #[test]
    fn asset_link_cannot_tell_a_plan_from_an_outcome() {
        let plan = "Location: crates/amux-server/src/api/board.rs. \
                    Add the check there. Source: docs/fleet-friction-review.md";
        assert!(
            has_asset_link(plan),
            "the done link gate is satisfied by a card that has done nothing yet"
        );
        // Which is precisely why evidence is a separate column: this same text,
        // as evidence, is a plan, but nothing in its SHAPE says so — the
        // discrimination comes from the field being one nobody has written yet
        // when the card is filed, not from parsing the prose.
        assert_eq!(evidence_verdict(plan), EvidenceVerdict::Ok);
    }

    #[test]
    fn evidence_verdict_separates_proof_from_prose() {
        // Prose with nothing to re-run: the closes this card exists to stop.
        for prose in [
            "implemented",
            "done",
            "fixed it and closed out",
            "addressed review",
        ] {
            assert_eq!(
                evidence_verdict(prose),
                EvidenceVerdict::NoArtifact,
                "{prose}"
            );
        }
        assert_eq!(evidence_verdict(""), EvidenceVerdict::Missing);
        assert_eq!(evidence_verdict("   \n  "), EvidenceVerdict::Missing);

        // Things a reader can actually check.
        assert_eq!(
            evidence_verdict("ran `cargo test -p amux-server`, 412 passed"),
            EvidenceVerdict::Ok
        );
        assert_eq!(
            evidence_verdict("$ scripts/test-contended.sh -p amux-server"),
            EvidenceVerdict::Ok
        );
        assert_eq!(evidence_verdict("shipped as 53a868f"), EvidenceVerdict::Ok);
        assert_eq!(
            evidence_verdict("verified at https://amux.io/board"),
            EvidenceVerdict::Ok
        );
        assert_eq!(
            evidence_verdict("screenshot at /tmp/shots/board-mobile.png"),
            EvidenceVerdict::Ok
        );

        // The honest no-artifact answer (ethos rule 3) — and its abuse.
        assert_eq!(
            evidence_verdict("none: owner decided to stand this down, no code changed"),
            EvidenceVerdict::Ok
        );
        assert_eq!(
            evidence_verdict("none: n/a"),
            EvidenceVerdict::UnexplainedNone
        );
        assert_eq!(evidence_verdict("none:"), EvidenceVerdict::UnexplainedNone);
    }

    #[test]
    fn done_link_rule_is_a_handler_constraint_not_a_gate_criterion() {
        // The label is stable (the contract shows it).
        assert!(ASSET_LINK_CRITERION.starts_with("Link to the created asset"));
        // It is enforced in the handler, NOT folded into any gate list — no
        // type default across any status carries it, so the ack ladder tests
        // stay clean and a `gate_ack` never touches it.
        for ty in ["code", "investigation", "chore", "doc", "watch"] {
            for st in [
                TaskStatus::Doing,
                TaskStatus::Review,
                TaskStatus::Done,
                TaskStatus::Verified,
            ] {
                assert!(
                    !default_gates_for(ty, st).contains(&ASSET_LINK_CRITERION.to_string()),
                    "type {ty} / {st:?} default must not embed the link label"
                );
            }
        }
        // The default is ON when no scope opts out.
        assert!(done_link_required(Some("no-such-lane-xyz")));
        assert!(done_link_required(None));
    }

    fn tag_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE issue_tags (issue_id TEXT, tag TEXT, added_at REAL,
                PRIMARY KEY (issue_id, tag));",
        )
        .unwrap();
        conn
    }

    /// Every consumer matches this family as a PREFIX (`LIKE 'needs:you%'`), so
    /// a sub-tagged ask must count as already-asked — otherwise a card carrying
    /// `needs:you:decision` gets a second, duplicate `needs:you` stamped on it
    /// and the ask clock (`MIN(added_at)`) is silently reset to now.
    #[test]
    fn needs_you_helpers_match_the_prefix_every_consumer_uses() {
        for existing in ["needs:you", "needs:you:decision", "NEEDS:YOU"] {
            let conn = tag_db();
            conn.execute(
                "INSERT INTO issue_tags VALUES ('C-1', ?1, 100.0)",
                params![existing],
            )
            .unwrap();
            assert!(
                has_needs_you_tag(&conn, "C-1").unwrap(),
                "{existing} must count as asked"
            );
            assert!(
                !add_needs_you_tag(&conn, "C-1", 999).unwrap(),
                "{existing} is already an ask — stamping a second resets the clock"
            );
            let kept: f64 = conn
                .query_row(
                    "SELECT MIN(added_at) FROM issue_tags WHERE issue_id='C-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                kept, 100.0,
                "{existing}: the original ask time must survive"
            );
            assert_eq!(clear_needs_you_tags(&conn, "C-1").unwrap(), 1);
            assert!(!has_needs_you_tag(&conn, "C-1").unwrap());
        }
    }

    /// A card FILED straight into `needsyou` — never PATCHed, so no status
    /// transition ever fires — must still carry the ask. This is the case with
    /// no second chance: nothing touches the card again, so if the tag is not
    /// stamped at creation it is never stamped at all.
    ///
    /// Found by exercising the shipped POST path after fixing only the PATCH
    /// path, which is the ethos-rule-1 nesting trap: after adding a surfacing
    /// mechanism, ask what the mechanism itself filters out. 1 of the 23 cards
    /// in the 2026-08-11 live census got there this way.
    #[test]
    fn a_card_filed_directly_into_needsyou_carries_the_ask() {
        for (status, want) in [("needsyou", true), ("needs_you", true), ("todo", false)] {
            let conn = create_db();
            // A spend: the one kind of ask (with an outside send) that may
            // sit in needsyou (AMUX_BOARD_BLOCK_REASONS).
            let mut card = new_card(status);
            card.ask_type = Some("budget".into());
            let row = create_issue(&conn, &card, 1000).expect("create");
            assert_eq!(
                row.status, status,
                "the fixture must actually store {status}"
            );
            assert_eq!(
                has_needs_you_tag(&conn, &row.id).unwrap(),
                want,
                "filed as {status}: expected tagged={want}"
            );
        }
    }

    fn create_db() -> Connection {
        crate::db::migrate::test_memdb()
    }

    /// AMUX-4618. `blast_radius` was called once per needsyou row over a query
    /// the planner answers with `SCAN issues`, and its `LIKE '%id%'` is a
    /// SUBSTRING match, so it was both slow and wrong.
    #[test]
    fn blast_radius_counts_exact_dependents_in_one_pass() {
        let conn = create_db();
        let mk = |id: &str, deps: &str, status: &str| {
            conn.execute(
                "INSERT INTO issues (id, title, status, archived, depends_on, created, updated) \
                 VALUES (?1, 't', ?2, 0, ?3, 1, 1)",
                rusqlite::params![id, status, deps],
            )
            .unwrap();
        };
        // Two live cards depend on BR-1, one on BR-18.
        mk("BR-1", "[]", "needsyou");
        mk("BR-18", "[]", "needsyou");
        mk("a", r#"["BR-1"]"#, "todo");
        mk("b", r#"["BR-1"]"#, "todo");
        mk("c", r#"["BR-18"]"#, "todo");
        // Terminal and archived dependents must not count, which is the filter
        // the original query already had and this must keep.
        mk("d", r#"["BR-1"]"#, "done");

        let ids = vec!["BR-1".to_string(), "BR-18".to_string()];
        let r = blast_radius_many(&conn, &ids);

        // THE OVER-COUNT, which is the point of the exact match. `LIKE '%BR-1%'`
        // matches the row depending on BR-18, so the old path answered 3 here.
        // Measured on the live board: 26 such prefix collisions among ids that
        // are actually depended on.
        assert_eq!(
            r.get("BR-1"),
            Some(&2),
            "BR-18's dependent must not count toward BR-1: {r:?}"
        );
        assert_eq!(r.get("BR-18"), Some(&1));

        // POSITIVE CONTROL: the old substring query really does answer 3, so the
        // cell above is about a behaviour that changed rather than one that was
        // always right.
        assert_eq!(
            blast_radius(&conn, "BR-1"),
            3,
            "the substring query over-counts, which is why this exists"
        );

        // An id nobody depends on is 0 and PRESENT, not missing: the caller
        // scores every row and a missing key would silently become a default.
        let none = blast_radius_many(&conn, &["BR-999".to_string()]);
        assert_eq!(none.get("BR-999"), Some(&0));

        // No ids asked for, no work done.
        assert!(blast_radius_many(&conn, &[]).is_empty());
    }

    /// AMUX-3949. THE CARD'S CHECK: a card blocked in `review` and one blocked
    /// in `doing` must report DIFFERENT positions.
    ///
    /// Under `status='blocked'` they were the same state and the position was
    /// destroyed on the way in, which is exactly what you need when the block
    /// clears.
    #[test]
    fn blocked_is_a_dimension_so_the_lifecycle_position_survives() {
        let conn = create_db();
        let mut in_review = create_issue(&conn, &new_card("review"), 1000).expect("a");
        let mut in_doing = create_issue(&conn, &new_card("doing"), 1000).expect("b");

        in_review.blocked_on = Some("waiting on the KubeRay answer".into());
        in_doing.blocked_on = Some("waiting on the KubeRay answer".into());
        save_patched(&conn, &mut in_review).expect("save a");
        save_patched(&conn, &mut in_doing).expect("save b");

        let a = get_issue(&conn, &in_review.id).expect("read").expect("row");
        let b = get_issue(&conn, &in_doing.id).expect("read").expect("row");
        assert_eq!(a.status, "review", "a blocked card keeps where it was");
        assert_eq!(b.status, "doing", "and so does the other one");
        assert_ne!(
            a.status, b.status,
            "which is the whole point: two positions, one block"
        );
        assert_eq!(
            a.blocked_on.as_deref(),
            Some("waiting on the KubeRay answer")
        );

        // CLEARING IS INDEPENDENT of any status move. Blocking and unblocking
        // must not require pretending the card changed position.
        in_doing.blocked_on = None;
        save_patched(&conn, &mut in_doing).expect("clear");
        let b2 = get_issue(&conn, &in_doing.id).expect("read").expect("row");
        assert_eq!(b2.blocked_on, None, "the dimension clears");
        assert_eq!(
            b2.status, "doing",
            "and the position is untouched by the clear"
        );
    }

    /// CONTROL, and the one that keeps this from being a regression: the LEGACY
    /// `status='blocked'` spelling still exists on 66 cards owned by other lanes,
    /// which this work deliberately did not rewrite (ethos rule 8). Both
    /// spellings must remain recognisable as blocked.
    ///
    /// A consumer honouring only the new field would silently make every legacy
    /// blocked card workable -- worse than the position-destroying status it
    /// replaces, because at least that one was visible.
    #[test]
    fn the_legacy_blocked_status_is_still_blocked() {
        let conn = create_db();
        let legacy = create_issue(&conn, &new_card("blocked"), 1000).expect("legacy");
        let row = get_issue(&conn, &legacy.id).expect("read").expect("row");
        assert_eq!(row.status, "blocked", "the legacy spelling is untouched");
        assert_eq!(
            row.blocked_on, None,
            "and it was NOT backfilled: 66 of the 67 belong to other lanes"
        );
        // The frontier's candidate query is `status='todo'`, so a legacy blocked
        // card is excluded by position. Asserted here so that if anyone widens
        // that query, this cell says what it costs.
        assert_ne!(
            row.status, "todo",
            "a legacy blocked card is not a todo candidate"
        );
    }

    /// AMUX-3948. THE CARD'S OWN CHECK: a card whose blocker is open must not
    /// appear on the frontier, and must appear the moment the blocker closes.
    ///
    /// Driven through `deps_blocking`, the SHARED predicate the drive loop uses,
    /// rather than a re-derivation. AMUX-3814 is why: a parallel re-derivation of
    /// "which statuses are terminal" swept in an extra one and reddened an
    /// invariant for 8 days.
    #[test]
    fn a_card_appears_on_the_frontier_the_moment_its_blocker_closes() {
        let conn = create_db();
        let mut blocker = create_issue(&conn, &new_card("todo"), 1000).expect("blocker");
        let mut dependent = create_issue(&conn, &new_card("todo"), 1000).expect("dependent");
        dependent.depends_on = vec![blocker.id.clone()];
        save_patched(&conn, &mut dependent).expect("save deps");

        let blocked = crate::runtime_jobs::board_drive::deps_blocking(&conn, &dependent);
        assert_eq!(blocked, vec![blocker.id.clone()], "an open blocker blocks");

        // CONTROL, and the half that stops this passing for the wrong reason: a
        // card with NO dependencies is never blocked. Without it, a predicate
        // that returned "blocked" for everything would satisfy the assertion
        // above and the frontier would always be empty.
        assert!(
            crate::runtime_jobs::board_drive::deps_blocking(&conn, &blocker).is_empty(),
            "a card with no dependencies must never be blocked"
        );

        // Done is implementation completion, not verified dependency success.
        blocker.status = "done".into();
        blocker.updated = 2000;
        save_patched(&conn, &mut blocker).expect("close blocker");
        assert_eq!(
            crate::runtime_jobs::board_drive::deps_blocking(&conn, &dependent),
            vec![blocker.id.clone()]
        );
        blocker.status = "verified".into();
        save_patched(&conn, &mut blocker).expect("verify blocker");
        assert!(crate::runtime_jobs::board_drive::deps_blocking(&conn, &dependent).is_empty());

        // A missing or discarded required artifact is not successful delivery.
        // The owner can explicitly remove a no-longer-required relationship.
        dependent.depends_on = vec!["AMUX-DOES-NOT-EXIST".into()];
        assert!(
            save_patched(&conn, &mut dependent).is_err(),
            "new missing dependencies are rejected"
        );
        // A historical dangling row still reads as blocked, never successful.
        conn.execute(
            "UPDATE issues SET depends_on='[\"AMUX-DOES-NOT-EXIST\"]' WHERE id=?1",
            [&dependent.id],
        )
        .unwrap();
        assert_eq!(
            crate::runtime_jobs::board_drive::deps_blocking(&conn, &dependent),
            dependent.depends_on
        );
        blocker.status = "discarded".into();
        save_patched(&conn, &mut blocker).unwrap();
        dependent.depends_on = vec![blocker.id.clone()];
        assert_eq!(
            crate::runtime_jobs::board_drive::deps_blocking(&conn, &dependent),
            dependent.depends_on
        );
        dependent.depends_on.clear();
        save_patched(&conn, &mut dependent).unwrap();
        assert!(crate::runtime_jobs::board_drive::deps_blocking(&conn, &dependent).is_empty());
    }

    /// AMUX-3947. entered_state_at records the TRANSITION, and an ordinary edit
    /// must not move it.
    ///
    /// The second half is the one that carries the value. Stamping on every
    /// write is easy and would pass a naive "the column is populated" check
    /// while making "in review for 9 days" read as 0 days the moment anybody
    /// appends a progress note -- reporting the opposite of the bottleneck this
    /// column exists to surface.
    #[test]
    fn entered_state_at_records_the_transition_not_the_touch() {
        let conn = create_db();
        let mut row = create_issue(&conn, &new_card("todo"), 1000).expect("create");
        assert_eq!(
            row.entered_state_at,
            Some(1000),
            "a new card enters its first status now"
        );

        // 1. A real transition re-stamps.
        row.status = "doing".into();
        row.updated = 2000;
        save_patched(&conn, &mut row).expect("save");
        assert_eq!(
            row.entered_state_at,
            Some(2000),
            "moving status stamps the moment of entry"
        );

        // 2. THE ARM THAT MATTERS: an ordinary edit does NOT.
        row.desc = "a progress note, five days later".into();
        row.updated = 7000;
        save_patched(&conn, &mut row).expect("save");
        assert_eq!(
            row.entered_state_at,
            Some(2000),
            "an edit is not a transition; moving this would erase the age it measures"
        );
        let back = get_issue(&conn, &row.id).expect("read").expect("row");
        assert_eq!(
            back.entered_state_at,
            Some(2000),
            "and it survives the round trip"
        );

        // 3. Moving again re-stamps, so the field tracks the CURRENT state.
        row.status = "review".into();
        row.updated = 9000;
        save_patched(&conn, &mut row).expect("save");
        assert_eq!(row.entered_state_at, Some(9000));
    }

    /// A PRE-0040 CARD KEEPS ITS NULL until it actually moves.
    ///
    /// Nothing was backfilled, and this pins why: `updated` is the last TOUCH,
    /// so backfilling from it would have reported a card sitting in review since
    /// August as "in review for 0 days" if anyone had appended a note that day.
    /// NULL means not measured, which is true and is what consumers must render.
    #[test]
    fn a_card_that_predates_the_column_reads_unmeasured_not_zero() {
        let conn = create_db();
        conn.execute(
            "INSERT INTO issues (id,title,status,created,updated) \
             VALUES ('OLD-1','legacy','review',1,5000)",
            [],
        )
        .unwrap();
        let mut row = get_issue(&conn, "OLD-1").expect("read").expect("row");
        assert_eq!(
            row.entered_state_at, None,
            "no backfill: absence is the honest answer"
        );

        // An unrelated edit must NOT invent a value for it.
        row.desc = "touched".into();
        row.updated = 6000;
        save_patched(&conn, &mut row).expect("save");
        assert_eq!(
            row.entered_state_at, None,
            "touching a legacy card must not fabricate a state-entry time"
        );

        // It self-heals the moment the card actually moves.
        row.status = "done".into();
        row.updated = 8000;
        save_patched(&conn, &mut row).expect("save");
        assert_eq!(
            row.entered_state_at,
            Some(8000),
            "a real move makes it measured"
        );
    }

    /// AMUX-3946. The continuation gate's predicate, both arms.
    ///
    /// The refusal is the headline; the ACCEPTANCE is what stops the fix from
    /// being a blanket refusal that lanes route around with --force.
    #[test]
    fn a_claim_needs_a_next_action_a_stranger_could_act_on() {
        assert_eq!(continuation_verdict(""), ContinuationVerdict::Missing);
        assert_eq!(continuation_verdict("   "), ContinuationVerdict::Missing);
        // Real specimens of the shrug this exists to refuse.
        assert_eq!(
            continuation_verdict("wip"),
            ContinuationVerdict::NotASentence
        );
        assert_eq!(
            continuation_verdict("continue"),
            ContinuationVerdict::NotASentence
        );
        // ACCEPTED, and it has to be, or the gate is unsatisfiable.
        assert_eq!(
            continuation_verdict("Rerun compatibility test 07 against KubeRay 1.4"),
            ContinuationVerdict::Ok
        );
        // THE HONEST EDGE, stated rather than hidden: this gate can force a
        // sentence, not sincerity. "still working on it" is four words and
        // passes. Three words is the floor at which somebody has had to think
        // about the reader, and no predicate here can do better than that.
        assert_eq!(
            continuation_verdict("still working on it"),
            ContinuationVerdict::Ok
        );
    }

    /// SCOPE. The gate is on `doing` and nowhere else, and the other states are
    /// asserted rather than assumed: a gate that quietly applied to `review`
    /// too would refuse transitions nobody was warned about.
    #[test]
    fn the_continuation_gate_applies_to_doing_and_nothing_else() {
        assert!(continuation_applies(TaskStatus::Doing));
        for st in [
            TaskStatus::Todo,
            TaskStatus::Review,
            TaskStatus::NeedsYou,
            TaskStatus::Done,
            TaskStatus::Verified,
            TaskStatus::Discarded,
        ] {
            assert!(
                !continuation_applies(st),
                "{st:?} must not be gated by Phase 1"
            );
        }
    }

    /// OPT-IN, and OFF by default. Decision 3 on AMUX-3945: this is a cost, and
    /// it lands on 52 lanes at once, so amux eats it first.
    ///
    /// The env override is asserted in both directions because a flag that can
    /// only be turned ON is not a flag, and this one has to be switchable off
    /// by a lane it is hurting without a deploy.
    #[test]
    fn the_continuation_gate_is_off_until_a_lane_opts_in() {
        // A guard so this cannot leak into other tests in the binary.
        struct Restore(Option<String>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var(CONTINUATION_REQUIRED_KEY, v),
                    None => std::env::remove_var(CONTINUATION_REQUIRED_KEY),
                }
            }
        }
        let _r = Restore(std::env::var(CONTINUATION_REQUIRED_KEY).ok()); // env-raw-ok: test restores the process value

        std::env::remove_var(CONTINUATION_REQUIRED_KEY);
        assert!(!continuation_required(Some("some-lane")), "default is OFF");
        assert!(
            !continuation_required(None),
            "an unattributed caller is not gated"
        );

        std::env::set_var(CONTINUATION_REQUIRED_KEY, "1");
        assert!(
            continuation_required(Some("some-lane")),
            "env can turn it on"
        );
        std::env::set_var(CONTINUATION_REQUIRED_KEY, "0");
        assert!(!continuation_required(Some("some-lane")), "and off again");
    }

    /// THE WRITE MUST SURVIVE THE ROUND TRIP.
    ///
    /// Adding a column to a struct and to a SELECT while forgetting the UPDATE
    /// is the exact shape of the silent-drop bugs this file already records
    /// (AC-323: a field that lands in `ignored_fields` and does nothing). The
    /// gate would then refuse a card whose `next_action` had been written and
    /// discarded, which is worse than having no gate.
    #[test]
    fn the_continuation_fields_survive_save_and_reload() {
        let conn = create_db();
        let mut row = create_issue(&conn, &new_card("todo"), 1000).expect("create");
        assert_eq!(
            row.next_action, None,
            "a fresh card carries no continuation"
        );

        row.next_action = Some("Rerun compatibility test 07 against KubeRay 1.4".into());
        row.last_result = Some("E2E 07 failed on namespace-scoped discovery".into());
        row.unresolved = Some("Do multiple namespaces need support?".into());
        save_patched(&conn, &mut row).expect("save");

        let back = get_issue(&conn, &row.id).expect("read").expect("row");
        assert_eq!(
            back.next_action.as_deref(),
            Some("Rerun compatibility test 07 against KubeRay 1.4")
        );
        assert_eq!(
            back.last_result.as_deref(),
            Some("E2E 07 failed on namespace-scoped discovery")
        );
        assert_eq!(
            back.unresolved.as_deref(),
            Some("Do multiple namespaces need support?")
        );
    }

    /// AMUX-3609. The write rule lives in `save_patched`, so these drive the
    /// real function rather than a paraphrase of it.
    ///
    /// The third case is the one that motivated putting the rule behind the
    /// previous status instead of behind `closed_at IS NULL`: almost every
    /// closed card on this board predates the column and backfilled to NULL, so
    /// a stateless rule would stamp a card closed in June with today's date on
    /// its next unrelated edit. A fabricated date wearing the authority of a
    /// real one is worse than the NULL it replaces.
    #[test]
    fn closed_at_records_the_transition_not_the_touch() {
        let conn = create_db();
        let mut row = create_issue(&conn, &new_card("doing"), 1000).expect("create");
        assert_eq!(row.closed_at, None, "an open card has no close time");

        // 1. Closing stamps it.
        row.status = "done".into();
        row.updated = 2000;
        save_patched(&conn, &mut row).unwrap();
        let after_close = get_issue(&conn, &row.id).unwrap().unwrap();
        assert_eq!(
            after_close.closed_at,
            Some(2000),
            "closing must stamp the close time"
        );

        // 2. An UNRELATED edit while already closed must not move it. This is
        //    what makes the field mean "when it closed" rather than "when it
        //    was last touched while closed", which would just be `updated`
        //    again and would reproduce the whole bug one column over.
        let mut touched = after_close.clone();
        touched.desc = "a later comment".into();
        touched.updated = 5000;
        save_patched(&conn, &mut touched).unwrap();
        assert_eq!(
            get_issue(&conn, &row.id).unwrap().unwrap().closed_at,
            Some(2000),
            "commenting on a closed card must not restamp its close time"
        );

        // 3. THE FABRICATION CASE. A card that is already closed and carries a
        //    NULL close time (every pre-column row whose journal was reaped)
        //    must stay NULL through an unrelated edit. Honest ignorance beats a
        //    confident wrong date.
        conn.execute(
            "UPDATE issues SET closed_at = NULL WHERE id = ?1",
            params![row.id],
        )
        .unwrap();
        let mut legacy = get_issue(&conn, &row.id).unwrap().unwrap();
        assert_eq!(
            legacy.closed_at, None,
            "fixture must actually be NULL or this proves nothing"
        );
        legacy.desc = "another comment".into();
        legacy.updated = 9000;
        save_patched(&conn, &mut legacy).unwrap();
        assert_eq!(
            get_issue(&conn, &row.id).unwrap().unwrap().closed_at,
            None,
            "an unrelated edit must NOT invent a close date for a card that never recorded one"
        );

        // 4. Reopening clears it. Leaving a stale stamp would make
        //    `closed_at IS NOT NULL` mean "was closed once" while reading like
        //    "is closed".
        // The card is currently `done` with a NULL stamp (case 3 left it there),
        // so REOPEN first — setting `done` on a card that is already `done` is
        // not a transition and would prove nothing. The first draft of this
        // test did exactly that and went red, which is the check working.
        let mut back = get_issue(&conn, &row.id).unwrap().unwrap();
        back.status = "doing".into();
        back.updated = 9_500;
        save_patched(&conn, &mut back).unwrap();
        assert_eq!(get_issue(&conn, &row.id).unwrap().unwrap().closed_at, None);

        let mut reclosed = get_issue(&conn, &row.id).unwrap().unwrap();
        reclosed.status = "done".into();
        reclosed.updated = 10_000;
        save_patched(&conn, &mut reclosed).unwrap();
        assert_eq!(
            get_issue(&conn, &row.id).unwrap().unwrap().closed_at,
            Some(10_000),
            "re-closing stamps the LATEST close, matching what the 0031 backfill picks (MAX, not MIN)"
        );

        let mut back2 = get_issue(&conn, &row.id).unwrap().unwrap();
        back2.status = "doing".into();
        back2.updated = 11_000;
        save_patched(&conn, &mut back2).unwrap();
        assert_eq!(
            get_issue(&conn, &row.id).unwrap().unwrap().closed_at,
            None,
            "reopening must clear the close time"
        );
    }

    /// All three terminal statuses stamp, and a non-terminal one does not.
    /// Without the negative this passes just as well against `is_terminal_status`
    /// returning true for everything, which would stamp every card on every
    /// write and make the column another spelling of `updated`.
    #[test]
    fn every_terminal_status_closes_and_no_other_one_does() {
        for st in ["done", "verified", "discarded"] {
            let conn = create_db();
            let mut row = create_issue(&conn, &new_card("doing"), 1000).expect("create");
            row.status = st.into();
            row.updated = 4242;
            save_patched(&conn, &mut row).unwrap();
            assert_eq!(
                get_issue(&conn, &row.id).unwrap().unwrap().closed_at,
                Some(4242),
                "{st} is terminal and must stamp"
            );
        }
        for st in ["todo", "doing", "review", "backlog"] {
            let conn = create_db();
            let mut row = create_issue(&conn, &new_card("todo"), 1000).expect("create");
            row.status = st.into();
            row.updated = 4242;
            save_patched(&conn, &mut row).unwrap();
            assert_eq!(
                get_issue(&conn, &row.id).unwrap().unwrap().closed_at,
                None,
                "{st} is not terminal and must not stamp"
            );
        }
    }

    /// A peer request is durable board state, and its callback becomes an
    /// outbox item at the shared transition choke point exactly once. This
    /// deliberately uses `save_patched` directly rather than the HTTP handler:
    /// board-drive, epic completion and future actors all reach this path too.
    #[test]
    fn terminal_transition_arms_one_durable_peer_callback() {
        let conn = create_db();
        let mut new = new_card("todo");
        new.item_type = "chore".into();
        new.requested_by = Some("requester".into());
        new.callback_session = Some("requester".into());
        new.callback_prompt = Some("Start the dependent release card.".into());
        let mut row = create_issue(&conn, &new, 1000).expect("create request");

        assert_eq!(row.requested_by.as_deref(), Some("requester"));
        assert_eq!(row.callback_state.as_deref(), Some("armed"));
        assert_eq!(row.snapshot()["callback"]["session"], "requester");

        // Ordinary progress must not fire the callback.
        row.desc.push_str("progress");
        row.updated = 2000;
        save_patched(&conn, &mut row).expect("save progress");
        assert_eq!(row.callback_state.as_deref(), Some("armed"));

        // The first non-terminal -> terminal edge creates the pending outbox.
        row.status = "done".into();
        row.updated = 3000;
        save_patched(&conn, &mut row).expect("finish");
        assert_eq!(row.callback_state.as_deref(), Some("pending"));
        assert_eq!(row.closed_at, Some(3000));

        // Later terminal edits carry the pending state; they do not re-arm or
        // mint a second delivery.
        row.desc.push_str(" more detail");
        row.updated = 4000;
        save_patched(&conn, &mut row).expect("terminal detail edit");
        let stored = get_issue(&conn, &row.id).unwrap().unwrap();
        assert_eq!(stored.callback_state.as_deref(), Some("pending"));
        assert!(stored.callback_message_id.is_none());
    }

    /// AF-681, reported by wingtip: `resolution_status` (now
    /// `completion_label_for_type`) read "verified" on a card that had
    /// actually DISCARDED, which looks like a false claim about the outcome.
    /// It is not an outcome at all -- it is `verified_is_meaningful(item_type)`,
    /// a constant for the TYPE that does not change no matter what happened to
    /// this specific card. Pin that a `code` card reports the SAME label
    /// whether it is still pending or has actually discarded, and that a
    /// non-code type reports "done" the same way -- proving the field cannot
    /// answer "how did this resolve", which is what `dependency_resolved` is for.
    #[test]
    fn completion_label_for_type_is_a_type_constant_not_an_outcome() {
        let conn = create_db();

        let mut code_card = new_card("todo");
        code_card.item_type = "code".into();
        code_card.requested_by = Some("requester".into());
        code_card.callback_session = Some("requester".into());
        let mut code_row = create_issue(&conn, &code_card, 1000).expect("create code card");
        assert_eq!(
            code_row.snapshot()["callback"]["completion_label_for_type"],
            "verified",
            "code's completion word is 'verified' before anything has happened"
        );

        code_row.status = "discarded".into();
        code_row.updated = 2000;
        save_patched(&conn, &mut code_row).expect("discard");
        assert_eq!(
            code_row.snapshot()["callback"]["completion_label_for_type"],
            "verified",
            "the label is UNCHANGED by discarding -- it never claimed to describe \
             what happened, only what this TYPE's completion is called"
        );
        assert_eq!(
            code_row.snapshot()["callback"]["dependency_resolved"],
            false,
            "the REAL per-card outcome lives here, not in the type label"
        );

        let mut chore_card = new_card("todo");
        chore_card.item_type = "chore".into();
        chore_card.requested_by = Some("requester".into());
        chore_card.callback_session = Some("requester".into());
        let chore_row = create_issue(&conn, &chore_card, 1000).expect("create chore card");
        assert_eq!(
            chore_row.snapshot()["callback"]["completion_label_for_type"],
            "done"
        );
    }

    #[test]
    fn needsyou_requires_a_routable_actor_a_real_question_and_an_exit() {
        assert_eq!(
            ask_verdict(
                "Ethan",
                "decision",
                "Which launch date should we use?",
                "The selected date is recorded on the card."
            ),
            AskVerdict::Ok
        );
        assert_eq!(
            ask_verdict(
                "human",
                "decision",
                "Which launch date should we use?",
                "The selected date is recorded on the card."
            ),
            AskVerdict::NoActor
        );
        assert_eq!(
            ask_verdict(
                "vendor-support",
                "external",
                "Waiting for their deployment response",
                "Their deployment response is attached to the card."
            ),
            AskVerdict::NotAQuestion
        );
        assert_eq!(
            ask_verdict("Ethan", "judgment", "Does this read well?", "done"),
            AskVerdict::NoUnblocks
        );
    }

    /// The column must reach the LIST, not only the full card. The board's slim
    /// payload has now dropped a needed column twice (`desc` at c207339,
    /// `reviewer` at AF-161), and the motivating question here — which cards
    /// closed in this window — is a list query, so omitting it would ship the
    /// column and withhold it from its only caller.
    #[test]
    fn closed_at_is_in_the_slim_list_payload_not_only_the_full_card() {
        let conn = create_db();
        let mut row = create_issue(&conn, &new_card("doing"), 1000).expect("create");
        row.status = "done".into();
        row.updated = 7777;
        save_patched(&conn, &mut row).unwrap();
        let closed = get_issue(&conn, &row.id).unwrap().unwrap();
        assert_eq!(closed.snapshot()["closed_at"], 7777);
        assert_eq!(
            closed.snapshot_slim()["closed_at"],
            7777,
            "a list consumer must be able to read the close time without fetching every card"
        );
    }

    fn new_card(status: &str) -> NewIssue {
        NewIssue {
            acceptance_criteria: None,
            next_action: None,
            title: "Ask the owner about pricing".into(),
            desc: String::new(),
            status: status.into(),
            session: Some("lane".into()),
            item_type: "code".into(),
            creator: "lane".into(),
            owner_type: "agent".into(),
            due: None,
            due_time: None,
            reviewer: None,
            shepherd: None,
            gate: vec![],
            depends_on: vec![],
            tags: vec![],
            ask_type: None,
            ask_question: None,
            ask_unblocks: None,
            ask_actor: None,
            source: None,
            requested_by: None,
            callback_session: None,
            callback_prompt: None,
        }
    }

    /// AMUX-3496 — snapshot_slim must be snapshot minus exactly {desc, log},
    /// on a row where every optional field is POPULATED (an empty row would
    /// pass with half the fields missing from both sides). If this fails,
    /// someone added a field to one serialization path and not the other.
    #[test]
    fn snapshot_slim_is_snapshot_minus_prose() {
        let conn = create_db();
        conn.execute(
            "INSERT INTO issues (id, title, desc, status, session, creator, due, created, \
                                 updated, owner_type, due_time, pinned, gcal_event_id, pos, \
                                 gate, shepherd, type, archived, depends_on, reviewer, log, \
                                 rev, source_ref, last_verified_at, version, epic) \
             VALUES ('F-1','t','prose body','doing','lane','me','2026-09-01', 100, 200, \
                     'agent','09:00', 1, 'gcal-1', 2.5, '[\"g1\"]', 'shep', 'code', 0, \
                     '[\"D-1\"]', 'rev-lane', 'log line', 3, 'src-ref', 150, 2, 'E-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issue_tags VALUES ('F-1','b',1.0),('F-1','a',2.0)",
            [],
        )
        .unwrap();
        let row = get_issue(&conn, "F-1").unwrap().unwrap();
        let mut full = row.snapshot();
        let slim = row.snapshot_slim();
        // The prose keys exist in full (with real content — the fixture check)
        // and nowhere in slim.
        let fo = full.as_object_mut().unwrap();
        assert_eq!(fo.remove("desc").unwrap(), serde_json::json!("prose body"));
        assert!(fo.remove("log").unwrap().as_str().is_some());
        assert_eq!(
            full, slim,
            "snapshot_slim drifted from snapshot minus prose"
        );
    }

    /// AF-346's TRAP, written BEFORE that optimisation lands rather than after.
    ///
    /// AF-346 proposes hydrating the slim list without `desc`/`log`, on the
    /// premise that "the slim serializer then drops both". It does not. The slim
    /// branch of `list_body` makes FIVE derivations over those two columns —
    /// `desc_len`, `log_n`, `desc_head`, `folded_n` and the NEEDS-YOU marker —
    /// and the SPA renders three of them. Hydrating without the prose blanks all
    /// five, for every card, silently.
    ///
    /// NOTHING WOULD HAVE CAUGHT IT. `capped_two_pass_equals_the_single_pass_it_
    /// replaced` below guards `hydrate_light` and does catch a prose-free
    /// hydration (verified by mutation: blanking desc/log there reds it) — but
    /// AF-346's own shape is a SEPARATE slim hydrate with `hydrate_light` kept
    /// for other callers, so that guard would not cover the new path. And
    /// `list_body`'s own slim tests construct `IssueRow` BY HAND with the prose
    /// populated, so they exercise the serializer and can never observe what
    /// hydration supplied. A test per component, none over the seam — the same
    /// shape as AF-429 and AF-438.
    ///
    /// The card's proposed test ("a slim list response must contain no
    /// desc/log") passes TODAY and would pass after the change, so it cannot
    /// discriminate. This one goes through the real hydration path and asserts
    /// the derived facts survive it.
    #[test]
    fn the_slim_lists_derived_facts_survive_whatever_hydration_supplies() {
        let conn = create_db();
        let now = 1_788_000_000i64;
        conn.execute(
            "INSERT INTO issues (id, title, \"desc\", status, session, created, updated, log, type) \
             VALUES ('D-1', 'a card', ?1, 'todo', 's', ?2, ?2, ?3, 'code')",
            rusqlite::params![
                "First line is the preview.\nNew task: folded one",
                now,
                "`10:00` did a thing\n`10:01` New task: folded two",
            ],
        )
        .unwrap();

        // BOTH hydrations, same assertions. The doc comment above predicted that
        // AF-346 would add "a SEPARATE slim hydrate ... so that guard would not
        // cover the new path". It does not have to be a separate guard: running
        // the identical assertions over both modes is what makes the new path
        // unable to differ from the old one, and a mode added later without a
        // row here fails to compile rather than silently going uncovered.
        for prose in [Prose::Full, Prose::SlimDerivations] {
            let (kept, _, _) =
                list_issues_capped(&conn, &[], &[], ArchivedFilter::All, 100, prose).unwrap();
            let row = kept
                .iter()
                .find(|r| r.id == "D-1")
                .expect("the seeded card");
            let slim = crate::api::board::list_body(row, true, false);

            // The diet still holds: the prose itself is not shipped.
            assert!(
                slim["desc"].is_null(),
                "slim must not ship the prose ({prose:?})"
            );
            assert!(slim["log"].is_null(), "{prose:?}");

            // ...and every derivation over it survived the round trip. These are
            // the assertions the card's proposed test does not make.
            assert_eq!(
                slim["desc_head"], "First line is the preview.",
                "app.js renders this as the card preview — blank means every card lost its preview ({prose:?})"
            );
            assert_eq!(
                slim["folded_n"], 2,
                "counts 'New task:' across desc AND log ({prose:?})"
            );
            assert_eq!(slim["desc_len"], 47, "{prose:?}");
            assert_eq!(slim["log_n"], 2, "{prose:?}");
        }
    }

    /// AF-346 — `cols_with_desc` substitutes into `COLS`, and a no-match is silent.
    ///
    /// `replacen` returns the input unchanged when the needle is absent, so a
    /// future rename of the desc column would leave the slim hydration selecting
    /// the WHOLE prose while still reporting rows as prefixed. That fails
    /// nothing at runtime and gives back the bug this card exists to fix, with
    /// the optimisation still apparently in place.
    ///
    /// Exactly once, not at-least-once: two occurrences and `replacen(.., 1)`
    /// would swap the first and leave the second selecting raw prose.
    #[test]
    fn cols_names_desc_exactly_once_so_the_substitution_cannot_silently_miss() {
        assert_eq!(
            COLS.matches(DESC_COL).count(),
            1,
            "COLS must name {DESC_COL} exactly once — cols_with_desc substitutes into it"
        );
        // A SENTINEL, not a realistic expression. The production replacement is a
        // CASE that reads `i."desc"` itself, so "the needle is gone afterwards"
        // is false for the real call and would be a test that only its own
        // fixture can pass. What must hold is that the substitution landed in
        // the projection and displaced the bare column.
        let swapped = cols_with_desc("'SENTINEL'");
        assert_ne!(
            swapped, COLS,
            "the substitution must actually change the projection"
        );
        assert!(
            swapped.contains("'SENTINEL'"),
            "the expression must reach the projection"
        );
        assert!(
            !swapped.contains(DESC_COL),
            "a substitution that leaves the bare column behind selects the prose anyway: {swapped}"
        );
    }

    /// AF-346 — the derivations must survive a `desc` that arrives TRUNCATED.
    ///
    /// The test above seeds a 47-character desc, so `Prose::SlimDerivations`
    /// hydrates it whole and the prefix path never runs. Everything that can go
    /// wrong with this optimisation is on the other side of that boundary, so
    /// every string here is deliberately built to straddle it.
    ///
    /// The comparison is against the SAME derivations computed from the whole
    /// prose, taken from `Prose::Full` in the same test. Hardcoded expectations
    /// would drift with the fixture and, worse, would let both sides be wrong
    /// together.
    #[test]
    fn a_prefixed_desc_produces_the_same_slim_derivations_as_a_whole_one() {
        let conn = create_db();
        let now = 1_788_000_000i64;
        // LEADING BLANK AND WHITESPACE-ONLY LINES, so `desc_head` exercises the
        // "first NON-EMPTY line" rule rather than "first line" — the two agree
        // on almost every real card, which is how the difference stayed
        // invisible while it was measured as equivalent on 8,260 rows.
        let head = "HEAD LINE, the card preview";
        let pad = "padding that pushes past the prefix boundary. ".repeat(40);
        // `New task:` markers AFTER the 512-char cut, so `folded_n` cannot be
        // recomputed from what was hydrated. A fallback that counted the prefix
        // would return 0 here and 0 is a plausible-looking answer.
        let plain = format!("\n\n   \n{head}\n{pad}\nNew task: alpha\nNew task: beta\n");
        assert!(
            plain.chars().count() > DESC_PREFIX_CHARS,
            "the fixture must straddle the cut"
        );
        // A marker BEYOND the cut: this row must take the full-desc escape, or
        // the owner view silently loses the card's question.
        let marked = format!("{plain}NEEDS-YOU: does the escape fire?\n");
        // A NUL beyond the cut. SQLite LENGTH() stops at one, so this row must
        // also escape to the full column or `desc_len` comes back short.
        // The NUL goes in as an argument: `\u{0}` inside a format! literal reads
        // as a format placeholder to anyone skimming, and this cannot be misread.
        let nulled = format!("{plain}{}tail after the nul\n", '\u{0}');
        // A NUL BEFORE the cut in a long desc (AMUX-5374). LENGTH() stops at it,
        // so the short-desc arm sees a "short" desc and returns it whole, which
        // must still be the whole column, never a prefix that looks complete.
        let early_nul = format!("early{}{plain}", '\u{0}');
        for (id, desc) in [("P-1", &plain), ("P-2", &marked), ("P-3", &nulled), ("P-4", &early_nul)] {
            conn.execute(
                "INSERT INTO issues (id, title, \"desc\", status, session, created, updated, log, type) \
                 VALUES (?1, 'a card', ?2, 'todo', 's', ?3, ?3, ?4, 'code')",
                rusqlite::params![id, desc, now, "`10:00` one\n\n`10:01` two\n\n\n`10:02` three"],
            )
            .unwrap();
        }
        // A marker ONLY in the log (AMUX-5712). The pre-filter checks desc and
        // log separately; dropping the log arm must lose this row's escape.
        conn.execute(
            "INSERT INTO issues (id, title, \"desc\", status, session, created, updated, log, type) \
             VALUES ('P-5', 'a card', ?1, 'todo', 's', ?2, ?2, ?3, 'code')",
            rusqlite::params![plain, now, "`10:00` one\n\n`10:01` two\n\n\n`10:02` NEEDS-YOU: asked in the log"],
        )
        .unwrap();

        let (full, _, _) =
            list_issues_capped(&conn, &[], &[], ArchivedFilter::All, 100, Prose::Full).unwrap();
        let (slim, _, _) = list_issues_capped(
            &conn,
            &[],
            &[],
            ArchivedFilter::All,
            100,
            Prose::SlimDerivations,
        )
        .unwrap();

        // POSITIVE CONTROL FIRST. Without it every assertion below is vacuous:
        // if the prefix never engaged, the two hydrations are the same bytes and
        // "they agree" is a tautology.
        let p1 = slim.iter().find(|r| r.id == "P-1").unwrap();
        assert_eq!(
            p1.desc.chars().count(),
            DESC_PREFIX_CHARS,
            "P-1 must actually arrive truncated, or this test proves nothing"
        );
        assert!(p1.desc_prefixed.is_some(), "and must SAY it is truncated");
        // The escapes must NOT be truncated, and must say so the same way.
        for id in ["P-2", "P-3", "P-4", "P-5"] {
            let r = slim.iter().find(|r| r.id == id).unwrap();
            assert!(
                r.desc_prefixed.is_none(),
                "{id} carries a marker or a NUL, so it must escape to the whole column"
            );
            let f = full.iter().find(|r| r.id == id).unwrap();
            assert_eq!(r.desc, f.desc, "{id}'s escape must hydrate the SAME bytes");
        }

        // Now the claim: identical output, whichever way the row was loaded.
        for id in ["P-1", "P-2", "P-3", "P-5"] {
            let f = crate::api::board::list_body(
                full.iter().find(|r| r.id == id).unwrap(),
                true,
                false,
            );
            let s = crate::api::board::list_body(
                slim.iter().find(|r| r.id == id).unwrap(),
                true,
                false,
            );
            for k in [
                "desc_len",
                "desc_head",
                "log_n",
                "folded_n",
                "needsyou_note",
            ] {
                assert_eq!(f[k], s[k], "{id}: `{k}` differs between hydrations");
            }
            // Named individually too, so a failure says WHICH derivation broke
            // rather than only that two blobs differ.
            assert_eq!(
                s["desc_head"], head,
                "{id}: the preview must skip the blank lines"
            );
            assert_eq!(s["folded_n"], 2, "{id}: both markers are past the cut");
            assert_eq!(s["log_n"], 3, "{id}: blank log lines are not entries");
        }
        let p4 = |rows: &[IssueRow]| {
            crate::api::board::list_body(rows.iter().find(|r| r.id == "P-4").unwrap(), true, false)
        };
        assert_eq!(
            p4(&slim)["desc_len"],
            p4(&full)["desc_len"],
            "P-4: an early NUL must not shorten desc_len"
        );
        // And the marker, which is the derivation the prefix cannot serve at all.
        let m =
            crate::api::board::list_body(slim.iter().find(|r| r.id == "P-2").unwrap(), true, false);
        assert_eq!(m["needsyou_note"], "does the escape fire?");
        let n =
            crate::api::board::list_body(slim.iter().find(|r| r.id == "P-3").unwrap(), true, false);
        assert_eq!(
            n["desc_len"],
            nulled.chars().count(),
            "a NUL-carrying desc must report its REAL length; SQLite LENGTH() stops at the NUL"
        );
    }

    /// AMUX-3491 — list_issues_capped is an OPTIMIZATION and must be
    /// byte-equivalent to the single-pass it replaced, across every axis the
    /// two passes could disagree on: filter canon, sort ties (shared
    /// `updated`), pins, explicit pos, the terminal cap, archived scoping,
    /// tags (the join only the hydration pass runs), and a deleted row.
    /// Rows compare by (id, desc, tags, log) so a hydration that dropped or
    /// misordered prose cannot pass on ids alone.
    #[test]
    fn capped_two_pass_equals_the_single_pass_it_replaced() {
        let conn = create_db();
        let statuses = [
            "todo",
            "done",
            "verified",
            "doing",
            "discarded",
            "backlog",
            "needsyou",
        ];
        for i in 0..40 {
            let id = format!("C-{i:02}");
            conn.execute(
                // `created` mirrors `updated` (?6): the real schema has it NOT NULL
                // with no default, which the old hand-rolled fixture hid behind
                // `created INTEGER NOT NULL DEFAULT 0` (AF-328).
                "INSERT INTO issues (id, title, desc, status, session, updated, created, pos, pinned, \
                                     archived, log, deleted) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    id,
                    format!("card {i}"),
                    format!("desc-{i} with prose"),
                    statuses[i % statuses.len()],
                    format!("lane{}", i % 3),
                    1000 + ((i % 7) as i64) * 10, // deliberate updated ties
                    if i % 5 == 0 { i as f64 } else { 0.0 },
                    i64::from(i % 11 == 0),
                    i64::from(i % 6 == 0),
                    if i % 4 == 0 { Some(format!("log-{i}")) } else { None },
                    if i == 39 { Some(1i64) } else { None },
                ],
            )
            .unwrap();
            if i % 3 == 0 {
                conn.execute(
                    "INSERT INTO issue_tags VALUES (?1, 'zeta', 1.0), (?1, 'alpha', 2.0)",
                    params![format!("C-{i:02}")],
                )
                .unwrap();
            }
        }
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let cases: Vec<(Vec<String>, Vec<String>, ArchivedFilter, i64)> = vec![
            (vec![], vec![], ArchivedFilter::All, 5), // cap must engage
            (vec![], vec![], ArchivedFilter::All, 0), // uncapped
            (s(&["done"]), vec![], ArchivedFilter::ActiveOnly, 3),
            (vec![], s(&["lane1"]), ArchivedFilter::All, 2),
            (s(&["needs_you"]), vec![], ArchivedFilter::All, 100), // canon spelling
            (vec![], vec![], ArchivedFilter::ArchivedOnly, 1),
        ];
        let mut cap_engaged_somewhere = false;
        for (status_f, session_f, archived, limit) in cases {
            let (single, st, sk) = cap_terminal(
                list_issues(&conn, &status_f, &session_f, archived).unwrap(),
                limit,
            );
            let (fused, ft, fk) =
                list_issues_capped(&conn, &status_f, &session_f, archived, limit, Prose::Full)
                    .unwrap();
            let key = |r: &IssueRow| (r.id.clone(), r.desc.clone(), r.tags.clone(), r.log.clone());
            assert_eq!(
                single.iter().map(key).collect::<Vec<_>>(),
                fused.iter().map(key).collect::<Vec<_>>(),
                "rows diverged for {status_f:?}/{session_f:?}/{archived:?}/limit={limit}"
            );
            assert_eq!((st, sk), (ft, fk), "cap counts diverged for limit={limit}");
            if st > sk {
                cap_engaged_somewhere = true;
            }
        }
        // The equivalence means nothing if no case ever engaged the cap.
        assert!(
            cap_engaged_somewhere,
            "fixture too small: the terminal cap never engaged"
        );

        // AMUX-3503: the QUOTA two-pass must equal quota-over-single-pass the
        // same way. done_limit=2 engages the done/discarded quota (fixture
        // holds ~11 such rows) while verified rides its 300-floor untrimmed —
        // both branches exercised, asserted non-vacuously below.
        let single_q = sse_terminal_quota(
            list_issues(&conn, &[], &[], ArchivedFilter::All).unwrap(),
            2,
        );
        let fused_q =
            list_issues_quota(&conn, &[], &[], ArchivedFilter::All, 2, Prose::Full).unwrap();
        let key = |r: &IssueRow| (r.id.clone(), r.desc.clone(), r.tags.clone(), r.log.clone());
        assert_eq!(
            single_q.iter().map(key).collect::<Vec<_>>(),
            fused_q.iter().map(key).collect::<Vec<_>>(),
            "quota rows diverged between single-pass and two-pass"
        );
        let done_kept = fused_q
            .iter()
            .filter(|r| matches!(r.status.as_str(), "done" | "discarded"))
            .count();
        let verified_kept = fused_q.iter().filter(|r| r.status == "verified").count();
        assert_eq!(done_kept, 2, "the done/discarded quota must have engaged");
        assert!(
            verified_kept > 2,
            "verified must ride its own floor, not the done quota"
        );
        // Nor if the deleted row leaked into either path.
        let (all, _, _) =
            list_issues_capped(&conn, &[], &[], ArchivedFilter::All, 0, Prose::Full).unwrap();
        assert!(
            all.iter().all(|r| r.id != "C-39"),
            "deleted row must stay invisible"
        );
        assert!(!all.is_empty());
    }

    /// CONTROL: the helpers must not be matching everything. An unrelated tag is
    /// neither an ask nor collateral damage when the ask is cleared.
    #[test]
    fn needs_you_helpers_leave_unrelated_tags_alone() {
        let conn = tag_db();
        conn.execute(
            "INSERT INTO issue_tags VALUES ('C-1','needs:review',100.0)",
            [],
        )
        .unwrap();
        assert!(
            !has_needs_you_tag(&conn, "C-1").unwrap(),
            "needs:review is not an ask"
        );
        assert!(
            add_needs_you_tag(&conn, "C-1", 200).unwrap(),
            "the first ask must be stamped"
        );
        assert_eq!(
            clear_needs_you_tags(&conn, "C-1").unwrap(),
            1,
            "only the ask goes"
        );
        let left: String = conn
            .query_row("SELECT tag FROM issue_tags WHERE issue_id='C-1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            left, "needs:review",
            "clearing the ask must not take other tags with it"
        );
    }

    #[test]
    fn a_stale_cycle_elsewhere_does_not_block_an_unrelated_edge() {
        // AC-335. GE-473 <-> MHC-256 is a real cycle between two CLOSED cards
        // owned by other lanes. Adding AC-331 -> AC-330, which shares no node
        // with it, was refused board-wide as "circular depends_on: GE-473 ->
        // MHC-256". New edges originate only at self_id, so a cycle without
        // self_id cannot be this caller's doing.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE issues (id TEXT PRIMARY KEY, depends_on TEXT, deleted INT);
             INSERT INTO issues VALUES ('GE-473',  '[\"MHC-256\"]', NULL);
             INSERT INTO issues VALUES ('MHC-256', '[\"GE-473\"]',  NULL);
             INSERT INTO issues VALUES ('AC-331',  '',               NULL);
             INSERT INTO issues VALUES ('AC-330',  '',               NULL);",
        )
        .unwrap();

        // The unrelated edge must be ALLOWED even though the board has a cycle.
        let unrelated = depends_on_cycle(&conn, "AC-331", &["AC-330".to_string()]).unwrap();
        assert!(
            unrelated.is_none(),
            "a stale cycle between two other cards blocked an unrelated edge: {unrelated:?}"
        );

        // CONTROL: a genuinely circular edge MUST still be refused, or this fix
        // would have removed the protection instead of scoping it.
        let real = depends_on_cycle(&conn, "AC-330", &["AC-331".to_string()]).unwrap();
        assert!(
            real.is_none(),
            "AC-330 -> AC-331 is not yet a cycle (AC-331 has no deps stored)"
        );
        conn.execute(
            "UPDATE issues SET depends_on='[\"AC-330\"]' WHERE id='AC-331'",
            [],
        )
        .unwrap();
        let real = depends_on_cycle(&conn, "AC-330", &["AC-331".to_string()]).unwrap();
        assert!(
            real.is_some(),
            "a real cycle through self_id must still be refused"
        );
    }

    #[test]
    fn sse_terminal_quota_gives_verified_its_own_floor() {
        // 400 verified + 150 done + 5 doing: Python keeps ALL doing, the 300
        // newest verified, and the 100 newest done — the lumped 100-cap
        // showed 9 of a 141-card bulk-verify while Python showed all of it.
        let mk = |i: i64, status: &str| IssueRow {
            lease_owner: None,
            lease_acquired_at: None,
            lease_heartbeat_at: None,
            lease_expires_at: None,
            lease_generation: 0,
            desc_prefixed: None,
            id: format!("T-{i}"),
            title: String::new(),
            desc: String::new(),
            status: status.into(),
            session: None,
            creator: String::new(),
            due: None,
            created: i,
            updated: i,
            owner_type: "human".into(),
            due_time: None,
            pinned: 0,
            gcal_event_id: None,
            pos: 0.0,
            notified: 0,
            gate: None,
            shepherd: None,
            item_type: "code".into(),
            archived: 0,
            depends_on: vec![],
            reviewer: None,
            epic: None,
            log: None,
            rev: 0,
            source_ref: None,
            evidence: None,
            ask_type: None,
            ask_question: None,
            ask_unblocks: None,
            ask_actor: None,
            entered_state_at: None,
            blocked_on: None,
            next_action: None,
            last_result: None,
            unresolved: None,
            last_verified_at: None,
            closed_at: None,
            version: 0,
            tags: vec![],
            source: None,
            acceptance_criteria: None,
            decision_question: None,
            decision_rationale: None,
            decision_supersedes: None,
            waiting_on: None,
            requested_by: None,
            callback_session: None,
            callback_prompt: None,
            callback_state: None,
            callback_message_id: None,
            callback_fired_at: None,
            callback_error: None,
        };
        let mut items: Vec<IssueRow> = Vec::new();
        for i in 0..400 {
            items.push(mk(i, "verified"));
        }
        for i in 400..550 {
            items.push(mk(i, "done"));
        }
        for i in 550..555 {
            items.push(mk(i, "doing"));
        }
        let kept = sse_terminal_quota(items, 100);
        let count = |s: &str| kept.iter().filter(|r| r.status == s).count();
        assert_eq!(count("verified"), 300);
        assert_eq!(count("done"), 100);
        assert_eq!(count("doing"), 5);
        // The newest survive: verified 399 kept, verified 0 evicted.
        assert!(kept.iter().any(|r| r.id == "T-399"));
        assert!(!kept.iter().any(|r| r.id == "T-0"));
    }

    #[test]
    fn internal_id_is_deterministic_and_distinct() {
        assert_eq!(internal_id("AMUX-1"), internal_id("AMUX-1"));
        assert_ne!(internal_id("AMUX-1"), internal_id("AMUX-2"));
        assert!(internal_id("AMUX-1").as_str().starts_with("tsk_"));
    }

    #[test]
    fn status_spellings_round_trip_the_python_vocabulary() {
        // Both spellings parse; the DB default spelling is the Python one.
        assert_eq!(parse_status("needsyou"), Some(TaskStatus::NeedsYou));
        assert_eq!(parse_status("needs_you"), Some(TaskStatus::NeedsYou));
        assert_eq!(db_status_spelling(TaskStatus::NeedsYou), "needsyou");
        // Writing back the status a row already has preserves ITS spelling.
        assert_eq!(status_to_db(TaskStatus::NeedsYou, "needs_you"), "needs_you");
        assert_eq!(status_to_db(TaskStatus::NeedsYou, "todo"), "needsyou");
        // Python _STATUS_ALIASES.
        assert_eq!(parse_status("in_review"), Some(TaskStatus::Review));
        assert_eq!(parse_status("resolved"), Some(TaskStatus::Done));
        assert_eq!(parse_status("wip"), Some(TaskStatus::Doing));
        assert_eq!(parse_status("someday"), None);
    }

    #[test]
    fn prefix_derivation_matches_python() {
        assert_eq!(prefix_from_session("my-project"), "MP");
        assert_eq!(prefix_from_session("orch"), "ORCH");
        assert_eq!(prefix_from_session("amux-cloud"), "AC");
        assert_eq!(prefix_from_session(""), "AMUX");
        assert_eq!(prefix_from_session("---"), "AMUX");
        assert_eq!(prefix_from_session("general-canvas-apps"), "GCA");
    }

    /// MG-2017's shape: notes before the ask was re-raised do not count, notes
    /// after it do, in order, and a note quoting "-> needsyou" stays a note.
    #[test]
    fn owner_notes_since_ask_reads_only_the_current_ask() {
        let mut log = append_log(None, "08:00", &ask_note_log_line("old@chat", "stale condition"));
        log = append_log(Some(&log), "08:05", "mxp-gs12: todo -> needsyou");
        log = append_log(Some(&log), "08:10", "mxp-gs12: desc +40 chars");
        log = append_log(Some(&log), "08:20", &ask_note_log_line("mxp-gs12@chat", "approved only if\nit never deletes Tailspin"));
        log = append_log(Some(&log), "08:30", &ask_note_log_line("api-anonymous", "also: card moved -> needsyou is fine"));
        assert_eq!(
            owner_notes_since_ask(&log),
            [
                "mxp-gs12@chat: approved only if it never deletes Tailspin",
                "api-anonymous: also: card moved -> needsyou is fine",
            ]
        );
        // A force move back into needsyou is a new ask too.
        log = append_log(Some(&log), "09:00", "force by x: todo->needsyou reason=r");
        assert!(owner_notes_since_ask(&log).is_empty());
        let long = "y".repeat(ASK_NOTE_MAX_CHARS + 5);
        assert!(ask_note_log_line("w", &long).contains("[clipped at 1200 of 1205 chars"));
    }

    /// AF-470: `append_log`'s line SHAPE for an entry (backtick-time, space,
    /// message) is unchanged from Python's; both cases here now also carry a
    /// leading date separator because neither `existing` argument has one
    /// yet. `today()` mirrors `append_log`'s own `chrono::Local::now()` call
    /// rather than hardcoding a date, so this test does not go stale.
    #[test]
    fn append_log_matches_python_format() {
        let today = format!("`{}`", chrono::Local::now().format("%Y-%m-%d"));
        assert_eq!(
            append_log(None, "12:01", "x -> y"),
            format!("{today}\n`12:01` x -> y")
        );
        // The separator lands right before the NEW entry, not retroactively
        // before the pre-existing one: `existing` has no separator at all,
        // so its own date is genuinely untracked, and the marker means "from
        // here, dates are tracked" -- it cannot honestly claim the old line
        // shared today's date too.
        assert_eq!(
            append_log(Some("`09:00` created\n"), "12:01", "a: todo -> doing"),
            format!("`09:00` created\n{today}\n`12:01` a: todo -> doing")
        );
    }

    /// AF-470. The property the card asked for: width is paid ONLY at a real
    /// day boundary. Once a separator for today already exists, a second
    /// same-day append must not add another one.
    #[test]
    fn append_log_adds_no_second_separator_on_the_same_day() {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let after_first = append_log(None, "09:00", "created");
        assert_eq!(after_first, format!("`{today}`\n`09:00` created"));
        let after_second = append_log(Some(&after_first), "09:15", "a: todo -> doing");
        assert_eq!(
            after_second,
            format!("`{today}`\n`09:00` created\n`09:15` a: todo -> doing"),
            "a second entry on the SAME day must not repeat the separator: {after_second}"
        );
    }

    /// AF-470. A log that already tracks dates, appended to on a NEW day,
    /// gets exactly one fresh separator -- not a re-statement of the old
    /// one, not silence.
    #[test]
    fn append_log_adds_a_fresh_separator_when_the_day_changes() {
        let existing = "`2020-01-01`\n`21:20` yesterday's last entry";
        let got = append_log(Some(existing), "08:25", "today's first entry");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert_eq!(
            got,
            format!("{existing}\n`{today}`\n`08:25` today's first entry"),
            "a real day change must get its own separator: {got}"
        );
    }

    /// AF-470. Every entry written before this feature existed has no
    /// separator at all -- TG-3239's own 74-entry log, exactly. The very
    /// next append must add one (marking "dates are tracked from here"), not
    /// retroactively guess at the untracked history above it.
    #[test]
    fn append_log_on_a_legacy_log_with_no_separator_convention_adds_one() {
        let legacy = "`21:20` old entry one\n`08:25` old entry two (next calendar day, unmarked)";
        let got = append_log(Some(legacy), "14:00", "first entry since the fix shipped");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert_eq!(
            got,
            format!("{legacy}\n`{today}`\n`14:00` first entry since the fix shipped")
        );
    }

    /// AF-470. The separator's own shape must never be mistaken for an
    /// ordinary entry needing a separator search to skip a false match --
    /// `date_separator` returns None for anything that is not EXACTLY
    /// `` `YYYY-MM-DD` `` alone on the line.
    #[test]
    fn date_separator_recognizes_only_the_exact_shape() {
        assert_eq!(date_separator("`2026-09-18`"), Some("2026-09-18"));
        assert_eq!(
            date_separator("`09:15` message"),
            None,
            "an ordinary entry is not a separator"
        );
        assert_eq!(
            date_separator("`2026-09-18` message"),
            None,
            "trailing text disqualifies it"
        );
        assert_eq!(
            date_separator("2026-09-18"),
            None,
            "must be backtick-wrapped"
        );
        assert_eq!(date_separator("`26-09-18`"), None, "must be 4-digit year");
    }

    #[test]
    fn gate_table_matches_python() {
        assert_eq!(
            default_gates_for("code", TaskStatus::Done),
            vec!["Implemented and merged", "Tests / lint pass"]
        );
        assert_eq!(
            default_gates_for("escalation", TaskStatus::Done),
            vec!["Outcome recorded in the item (what happened, and why it is closed)"]
        );
        // Unknown/legacy types inherit the strictest (code) gate.
        //
        // The example was `decision` until AF-323 made it a real type. Swapping
        // it keeps the assertion — an unlisted type still gets the code gate —
        // and drops the claim it had quietly acquired, that decision cards
        // BELONG at that bar. Five live cards did, and none of their owners
        // could close one honestly, because "Implemented and merged" is not a
        // sentence anyone can say truthfully about a choice the owner made.
        assert_eq!(
            default_gates_for("task", TaskStatus::Done),
            default_gates_for("code", TaskStatus::Done)
        );
        // And the type that came out of that fall-through now has its own bar,
        // which names the decider — the field whose absence lets a settled
        // question get re-asked.
        assert_eq!(
            default_gates_for("decision", TaskStatus::Done),
            vec!["The decision is recorded on the card: what was chosen, by whom, and when"]
        );
        assert_eq!(
            default_gates_for("watch", TaskStatus::Review),
            vec!["Fired: evidence of the triggering event recorded"]
        );
        // Ungated statuses stay ungated.
        assert!(default_gates_for("code", TaskStatus::Todo).is_empty());
    }

    /// AF-510. The whole point of the digest: oldest asks first, fleet-wide,
    /// regardless of which lane holds them -- the queue that actually costs
    /// the owner is the week-old backlog, not today's newest card.
    #[test]
    fn needsyou_digest_orders_oldest_first_fleet_wide() {
        let conn = crate::db::migrate::test_memdb();
        for (id, session, updated) in [
            ("NY-NEW", "lane-a", 1_900_000_000i64),
            ("NY-OLD", "lane-b", 1_000_000_000i64),
            ("NY-MID", "lane-a", 1_500_000_000i64),
        ] {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,created,updated) \
                 VALUES (?1,?1,'needsyou',?2,'agent',?3,?3)",
                params![id, session, updated],
            )
            .unwrap();
        }
        let (rows, total) = needsyou_digest(&conn, 2_000_000_000.0, 10).unwrap();
        assert_eq!(total, 3);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["NY-OLD", "NY-MID", "NY-NEW"],
            "must be oldest-asked-first, not insertion or session order"
        );
        assert!(rows[0].age_days > rows[1].age_days && rows[1].age_days > rows[2].age_days);
    }

    /// AF-510. autofix.rs's own lesson: "the owner digest emitted 92 cards in
    /// one SMS" is what makes a cap mandatory. This pins BOTH halves — the cap
    /// actually truncates, AND the true population survives the cap instead of
    /// disappearing with it (ethos rule 4: a capped list that does not report
    /// its own size reads as complete).
    #[test]
    fn needsyou_digest_caps_but_reports_the_true_total() {
        let conn = crate::db::migrate::test_memdb();
        for i in 0..5i64 {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,created,updated) \
                 VALUES (?1,?1,'needsyou','lane',   'agent',?2,?2)",
                params![format!("NY-{i}"), 1_000_000_000i64 + i],
            )
            .unwrap();
        }
        let (rows, total) = needsyou_digest(&conn, 2_000_000_000.0, 2).unwrap();
        assert_eq!(total, 5, "the true population must survive the cap");
        assert_eq!(rows.len(), 2, "the returned list must actually be capped");
        // And it must be the OLDEST two that survive the cut, not an arbitrary two.
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["NY-0", "NY-1"]
        );
    }

    /// AF-510. Mirrors the per-lane renag's own predicate exactly: a
    /// human-owned card is never renagged to a lane (there is no lane to
    /// renag), and a terminal card is not a live ask regardless of how it got
    /// tagged. Both must stay invisible to the digest for the same reason.
    #[test]
    fn needsyou_digest_excludes_human_owned_and_terminal_cards() {
        let conn = crate::db::migrate::test_memdb();
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,created,updated) \
             VALUES ('NY-HUMAN','t','needsyou','lane','human',1000000000,1000000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,created,updated) \
             VALUES ('NY-DONE','t','done','lane','agent',1000000000,1000000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issue_tags (issue_id,tag,added_at) VALUES ('NY-DONE','needs:you',1000000000)",
            [],
        )
        .unwrap();
        let (rows, total) = needsyou_digest(&conn, 2_000_000_000.0, 10).unwrap();
        let leaked_ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            total, 0,
            "neither a human-owned nor a terminal card is a live agent ask: {leaked_ids:?}"
        );
    }

    /// AF-510 / AC-178. The ask clock is the TAG's `added_at` when a tag
    /// exists, never `updated` — `updated` is last-touch, so a heavily
    /// commented-on ask would otherwise look newest right when it is most
    /// overdue. Matches board_drive.rs's own renag query byte for byte in
    /// intent: MIN(tag.added_at), falling back to `i.updated` only when no
    /// tag row exists at all.
    #[test]
    fn needsyou_digest_ages_by_the_tag_not_the_last_touch() {
        let conn = crate::db::migrate::test_memdb();
        // Asked long ago (tag), but touched (commented on) recently.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,created,updated) \
             VALUES ('NY-TAGGED','t','doing','lane','agent',1000000000,1_950_000_000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issue_tags (issue_id,tag,added_at) VALUES ('NY-TAGGED','needs:you-review',1_000_000_000)",
            [],
        )
        .unwrap();
        let (rows, _) = needsyou_digest(&conn, 2_000_000_000.0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].asked_at, 1_000_000_000.0,
            "asked_at must be the TAG's added_at, not the recent `updated` touch"
        );
    }
}

#[cfg(test)]
mod configured_gate_tests {
    use super::*;

    fn row(item_type: &str, gate: Option<&str>) -> IssueRow {
        IssueRow {
            lease_owner: None,
            lease_acquired_at: None,
            lease_heartbeat_at: None,
            lease_expires_at: None,
            lease_generation: 0,
            desc_prefixed: None,
            id: "T-1".into(),
            title: String::new(),
            desc: String::new(),
            status: "doing".into(),
            session: None,
            creator: String::new(),
            due: None,
            created: 0,
            updated: 0,
            owner_type: "agent".into(),
            due_time: None,
            pinned: 0,
            gcal_event_id: None,
            pos: 0.0,
            notified: 0,
            gate: gate.map(String::from),
            shepherd: None,
            item_type: item_type.into(),
            archived: 0,
            depends_on: vec![],
            reviewer: None,
            epic: None,
            log: None,
            rev: 0,
            source_ref: None,
            evidence: None,
            ask_type: None,
            ask_question: None,
            ask_unblocks: None,
            ask_actor: None,
            entered_state_at: None,
            blocked_on: None,
            next_action: None,
            last_result: None,
            unresolved: None,
            last_verified_at: None,
            closed_at: None,
            version: 0,
            tags: vec![],
            source: None,
            acceptance_criteria: None,
            decision_question: None,
            decision_rationale: None,
            decision_supersedes: None,
            waiting_on: None,
            requested_by: None,
            callback_session: None,
            callback_prompt: None,
            callback_state: None,
            callback_message_id: None,
            callback_fired_at: None,
            callback_error: None,
        }
    }

    /// `gate_custom` defaults absent; a row written by the seed has no flag.
    fn conn_with(gate: Option<&str>, custom: Option<i64>) -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE statuses (id TEXT PRIMARY KEY, label TEXT, position INTEGER,
             is_builtin INTEGER, gate TEXT, mode TEXT, gate_custom INTEGER);",
        )
        .unwrap();
        c.execute(
            "INSERT INTO statuses (id,label,position,is_builtin,gate,mode,gate_custom)
             VALUES ('done','Done',4,1,?1,'implicit',?2)",
            rusqlite::params![gate, custom],
        )
        .unwrap();
        c
    }

    /// Same shape as `conn_with`, seeded at `verified` instead of `done` — for
    /// tests exercising the code-type Verified defaults ("Deployed to prod",
    /// "Zero regressions", etc.), which `done` does not carry.
    fn conn_with_verified(gate: Option<&str>, custom: Option<i64>) -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE statuses (id TEXT PRIMARY KEY, label TEXT, position INTEGER,
             is_builtin INTEGER, gate TEXT, mode TEXT, gate_custom INTEGER);",
        )
        .unwrap();
        c.execute(
            "INSERT INTO statuses (id,label,position,is_builtin,gate,mode,gate_custom)
             VALUES ('verified','Verified',5,1,?1,'implicit',?2)",
            rusqlite::params![gate, custom],
        )
        .unwrap();
        c
    }

    // TRAP 1, and the reason this is not "prefer statuses.gate when set".
    // The table is TYPE-BLIND and was seeded from the CODE defaults. Honouring a
    // seeded row would put "Implemented and merged / Tests / lint pass" on a doc
    // card — the unsatisfiable gate that made 1,143 of 1,215 cards type `code`.
    #[test]
    fn a_seeded_row_does_not_override_type_aware_defaults() {
        let c = conn_with(
            Some(r#"["Implemented and merged","Tests / lint pass"]"#),
            None, // seeded: no human wrote this
        );
        let doc = effective_gate_configured(&c, &row("doc", None), TaskStatus::Done);
        assert_eq!(
            doc,
            default_gates_for("doc", TaskStatus::Done),
            "a doc card must keep its own gate when the column was never customised"
        );
        assert!(
            !doc.contains(&"Implemented and merged".to_string()),
            "the code gate must not leak onto a doc card: {doc:?}"
        );
    }

    // TRAP 2: "differs from the current default" cannot mean "customised",
    // because the seed DRIFTS — `verified` already diverges in the live DB.
    // Only the explicit flag counts.
    #[test]
    fn a_stale_seed_that_differs_from_the_default_is_still_not_a_customisation() {
        let c = conn_with(Some(r#"["CI/CD green (incl. e2e)"]"#), None);
        let got = effective_gate_configured(&c, &row("code", None), TaskStatus::Done);
        assert_eq!(got, default_gates_for("code", TaskStatus::Done));
    }

    #[test]
    fn an_operator_authored_gate_is_honoured() {
        let c = conn_with(
            Some(r#"["Signed off by the owner","Screenshot attached"]"#),
            Some(1),
        );
        let got = effective_gate_configured(&c, &row("code", None), TaskStatus::Done);
        assert_eq!(got, vec!["Signed off by the owner", "Screenshot attached"]);
    }

    /// A card's own override is MORE specific than a column default and keeps
    /// winning — otherwise configuring a column would silently retype every
    /// deliberately-special card on the board.
    #[test]
    fn a_card_override_still_beats_a_configured_column() {
        let c = conn_with(Some(r#"["Column rule"]"#), Some(1));
        let got = effective_gate_configured(
            &c,
            &row("code", Some(r#"["This card only"]"#)),
            TaskStatus::Done,
        );
        assert_eq!(got, vec!["This card only"]);
    }

    // ---- scoped gates: worker > group > global (RR-0051, 2026-08-11) ------

    fn add_session_gates(c: &rusqlite::Connection) {
        c.execute_batch(
            "CREATE TABLE session_gates (session TEXT NOT NULL, status TEXT NOT NULL,
             gate TEXT, PRIMARY KEY (session, status));",
        )
        .unwrap();
    }

    fn scope_gate(c: &rusqlite::Connection, scope: &str, status: &str, gate: &str) {
        c.execute(
            "INSERT INTO session_gates (session, status, gate) VALUES (?1, ?2, ?3)",
            rusqlite::params![scope, status, gate],
        )
        .unwrap();
    }

    fn row_for(session: &str, item_type: &str, gate: Option<&str>) -> IssueRow {
        let mut r = row(item_type, gate);
        r.session = Some(session.into());
        r
    }

    fn groups(names: &[&str]) -> std::collections::BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    /// AMUX-3607. The trail must record every tier CONSULTED, not only the
    /// winner, and must separate a tier that HELD a rule and lost from one that
    /// held nothing.
    ///
    /// That distinction is the whole feature. Under the old early-returning
    /// walk `outranked` was structurally unobservable: when the card override
    /// won, nothing ever asked the worker layer, so "a worker gate existed and
    /// was overridden" and "no worker gate exists" were the same silence. A
    /// trail that only names the winner answers "what applied" and cannot
    /// answer "why was this allowed", which is the question the owner's directive
    /// actually asks.
    ///
    /// One fixture, every verdict, because the claim is that the four are TOLD
    /// APART. Asserting `applied` alone would pass against a trail that labels
    /// every other tier identically, which is the version worth catching.
    #[test]
    fn the_trail_says_which_layers_lost_and_which_had_nothing_to_say() {
        let c = conn_with(None, None);
        add_session_gates(&c);
        // A worker gate AND a group gate both exist and both LOSE to the card
        // override. Under the old walk neither was ever read.
        scope_gate(&c, "backend", "done", r#"["worker rule"]"#);
        scope_gate(&c, "group:ops", "done", r#"["group rule"]"#);
        let row = row_for("backend", "code", Some(r#"["card rule"]"#));

        let t = effective_gate_trail(&c, &row, TaskStatus::Done, &groups(&["ops"]));
        assert_eq!(t.criteria, vec!["card rule"], "the winner must not change");
        assert_eq!(t.source, GateSource::Card);

        let by = |n: &str| {
            t.layers
                .iter()
                .find(|l| l.layer == n)
                .expect("every tier is present")
        };
        assert_eq!(t.layers.len(), 5, "all five tiers, always: {:?}", t.layers);

        assert_eq!(by("card").verdict, "applied");
        assert_eq!(by("card").criteria, vec!["card rule"]);

        // THE POINT. Both held a real rule and lost, and the rule they held is
        // reported — a rejected rule is the content of the answer to "why not
        // something else", not context for it.
        assert_eq!(by("worker").verdict, "outranked");
        assert_eq!(by("worker").criteria, vec!["worker rule"]);
        assert_eq!(
            by("worker").scope.as_deref(),
            Some("backend"),
            "name the scope so it can be re-read"
        );
        assert_eq!(by("group").verdict, "outranked");
        assert_eq!(by("group").criteria, vec!["group rule"]);
        assert_eq!(by("group").scope.as_deref(), Some("ops"));

        // Consulted, held nothing: could never have applied. Different fact,
        // different word.
        assert_eq!(by("column").verdict, "silent");
        assert!(by("column").criteria.is_empty());

        // The type default always holds something, so it is outranked here
        // rather than silent.
        assert_eq!(by("type_default").verdict, "outranked");
        assert!(!by("type_default").criteria.is_empty());

        // A SESSIONLESS card never had a worker or group tier to ask. Calling
        // that `silent` would report an empty answer from a scope nobody
        // queried, which is the same over-claim one layer along.
        let mut orphan = row_for("backend", "code", None);
        orphan.session = None;
        let t2 = effective_gate_trail(&c, &orphan, TaskStatus::Done, &groups(&["ops"]));
        let by2 = |n: &str| t2.layers.iter().find(|l| l.layer == n).unwrap();
        assert_eq!(by2("worker").verdict, "not_applicable");
        assert_eq!(by2("group").verdict, "not_applicable");
        assert_eq!(
            by2("type_default").verdict,
            "applied",
            "with no scope the type default wins"
        );
    }

    /// The one-line audit form. Asserted as a WHOLE STRING rather than by
    /// substring: this line is the permanent authorisation record on the card,
    /// and a substring check passes against a version that silently drops a
    /// tier, which is the one failure that matters here.
    #[test]
    fn the_audit_line_names_every_tier_and_its_verdict() {
        let c = conn_with(None, None);
        add_session_gates(&c);
        scope_gate(&c, "backend", "done", r#"["worker rule"]"#);
        scope_gate(&c, "group:ops", "done", r#"["g1","g2"]"#);
        let row = row_for("backend", "code", Some(r#"["card rule"]"#));
        let t = effective_gate_trail(&c, &row, TaskStatus::Done, &groups(&["ops"]));
        assert_eq!(
            t.log_line(),
            "authz: card=applied(1) worker:backend=outranked(1) group:ops=outranked(2) \
column=silent type:code=outranked(2)"
        );

        // The permissive case must still produce a line. "Nothing required this,
        // at any tier" is an authorisation answer; a trail that only appeared
        // when something blocked would make the permissive case the invisible
        // one, which is backwards for an audit record.
        let plain = row_for("nobody", "chore", None);
        let t2 = effective_gate_trail(&c, &plain, TaskStatus::Backlog, &groups(&[]));
        let line = t2.log_line();
        assert!(line.starts_with("authz: "), "{line}");
        assert_eq!(
            line.matches('=').count(),
            5,
            "all five tiers, always: {line}"
        );
        assert!(line.contains("card=silent"), "{line}");
    }

    /// `effective_gate_with_source` is a PROJECTION of the trail, not a second
    /// walk. Pinned because two spellings of a precedence is exactly the
    /// duplication this file warns about elsewhere, and the failure mode is
    /// silent: they agree until one is edited.
    #[test]
    fn the_summary_and_the_trail_cannot_disagree_about_the_winner() {
        let c = conn_with(None, None);
        add_session_gates(&c);
        scope_gate(&c, "backend", "done", r#"["worker rule"]"#);
        scope_gate(&c, "group:ops", "verified", r#"["group rule"]"#);
        for (row, target) in [
            (
                row_for("backend", "code", Some(r#"["card"]"#)),
                TaskStatus::Done,
            ),
            (row_for("backend", "code", None), TaskStatus::Done),
            (row_for("backend", "code", None), TaskStatus::Verified),
            (
                row_for("backend", "investigation", None),
                TaskStatus::Review,
            ),
        ] {
            let t = effective_gate_trail(&c, &row, target, &groups(&["ops"]));
            let (crit, src) = effective_gate_with_source(&c, &row, target, &groups(&["ops"]));
            assert_eq!(
                (crit, src),
                (t.criteria.clone(), t.source.clone()),
                "{target:?}"
            );
            // And the applied layer must be the one the source names.
            let applied: Vec<&str> = t
                .layers
                .iter()
                .filter(|l| l.verdict == "applied")
                .map(|l| l.layer)
                .collect();
            assert_eq!(applied.len(), 1, "exactly one tier applies: {applied:?}");
        }
    }

    /// AMUX-3567 REVIEW (amux-frustrations): the SOURCE at every rung.
    ///
    /// The gate VALUES were covered rung by rung; the tier that produced them
    /// was not, anywhere. Measured by mutation on the shipped tree: making
    /// `retype_would_help` return true for `Worker` AND `Group` left the entire
    /// `-p amux-server` suite green (1264 passed, the one failure an unrelated
    /// env-dependent alerts cell). So the advice "retyping will not change it"
    /// could invert for the two tiers the whole feature exists to surface and
    /// nothing would go red.
    ///
    /// That matters because the WRONG answer here is the incident: AF-168's
    /// reporter retyped TSPIN-2053 on a worker-scoped gate, watched it not
    /// re-derive, and concluded the override was pinned per-card. Worker and
    /// Group are exactly the rungs that were never asserted.
    ///
    /// The outcome clause must report, never assert a negative it cannot support.
    ///
    /// "Recorded terminal outcome: not supplied" was very nearly a CONSTANT.
    /// It reads `last_result`, which only `board next --result` writes; a lane
    /// closing a card uses `--outcome`, which goes to desc_append and evidence,
    /// and `last_result` is then overwritten by terminal_summary's own output
    /// and filtered out. So the clause announced "not supplied" almost every
    /// time, including directly above an evidence line carrying that outcome.
    ///
    /// mixpeek-frustrations, MS-1388, 2026-09-08: mixpeek-studio had done a full
    /// prod verification and recorded it; the callback still said not supplied.
    #[test]
    fn the_outcome_clause_is_omitted_rather_than_asserting_not_supplied() {
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        let add = |id: &str, last_result: Option<&str>| {
            conn.execute(
                "INSERT INTO issues (id, title, status, type, created, updated, last_result)
                 VALUES (?1, ?2, 'discarded', 'doc', ?3, ?3, ?4)",
                rusqlite::params![id, format!("t {id}"), 1_760_000_000.0_f64, last_result],
            )
            .expect("insert");
            get_issue(&conn, id).expect("read").expect("row")
        };

        // A card whose last_result is this function's OWN prior output, which is
        // the overwhelmingly common real state.
        let echoed = add(
            "C-ECHO",
            Some("Final outcome: discarded (from doing). Actions: 1 recorded."),
        );
        let (text, _) = terminal_summary(&conn, &echoed, "doing").expect("summary");
        assert!(
            !text.contains("not supplied"),
            "must not assert an absence it cannot support: {text}"
        );
        assert!(
            !text.contains("Recorded terminal outcome"),
            "the clause is omitted, not emptied: {text}"
        );
        assert!(
            text.starts_with("Final outcome: discarded (from doing)."),
            "{text}"
        );

        // A card with nothing recorded at all: same, no negative asserted.
        let bare = add("C-BARE", None);
        let (bare_text, _) = terminal_summary(&conn, &bare, "doing").expect("summary");
        assert!(!bare_text.contains("not supplied"), "{bare_text}");

        // THE CONTROL, and it is the one that matters: a REAL recorded outcome
        // must still be reported. Without this, deleting the clause entirely
        // would pass everything above.
        let real = add(
            "C-REAL",
            Some("Verified the CTA on studio.mixpeek.com; manifest chain checked."),
        );
        let (real_text, _) = terminal_summary(&conn, &real, "doing").expect("summary");
        assert!(
            real_text.contains("Recorded terminal outcome:"),
            "{real_text}"
        );
        assert!(
            real_text.contains("Verified the CTA on studio.mixpeek.com"),
            "{real_text}"
        );
    }

    /// AF-634. The rendered summary, not just the predicate. A capture shell
    /// discarded WITHOUT a fold used to get the generic clause list, whose
    /// "Tests/deployment/live evidence: not recorded" and "Linked assets: none
    /// recorded" are true of a message and describe a dropped task.
    #[test]
    fn a_discarded_capture_summary_does_not_read_like_a_dropped_task() {
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        let add = |id: &str, creator: &str, desc: &str, status: &str| {
            conn.execute(
                "INSERT INTO issues (id, title, status, type, created, updated, creator, \"desc\")
                 VALUES (?1, ?2, ?5, 'doc', ?3, ?3, ?4, ?6)",
                rusqlite::params![
                    id,
                    format!("t {id}"),
                    1_760_000_000.0_f64,
                    creator,
                    status,
                    desc
                ],
            )
            .expect("insert");
            get_issue(&conn, id).expect("read").expect("row")
        };

        let cap = add(
            "C-CAP",
            "amux",
            "**Prompt:** here is a finding you should know",
            "discarded",
        );
        let (text, _) = terminal_summary(&conn, &cap, "doing").expect("summary");
        assert!(text.contains("captured message"), "say what it was: {text}");
        assert!(
            text.contains("nothing is owed"),
            "and that nothing is outstanding: {text}"
        );
        assert!(
            !text.contains("Tests/deployment/live evidence"),
            "a message has no test evidence, and saying so reads as a missing one: {text}"
        );
        assert!(
            !text.contains("Linked assets: none recorded"),
            "nor any assets to have failed to produce: {text}"
        );

        // THE DISCRIMINATION, and it is the cell that keeps this from silencing
        // real reports. A genuine discarded card must KEEP the full clause list:
        // there, "evidence: not recorded" is a fact worth chasing.
        let real = add("C-REAL2", "some-lane", "Fix the retry loop", "discarded");
        let (real_text, _) = terminal_summary(&conn, &real, "doing").expect("summary");
        assert!(
            real_text.contains("Tests/deployment/live evidence"),
            "a real discarded task keeps the clause list: {real_text}"
        );
        assert!(!real_text.contains("captured message"), "{real_text}");

        // AND A CAPTURE THAT WAS NOT DISCARDED is ordinary work now: a lane
        // retitled it and did it. It must not be excused as a message.
        let done_cap = add("C-DONE", "amux", "**Prompt:** do the thing", "done");
        let (done_text, _) = terminal_summary(&conn, &done_cap, "doing").expect("summary");
        assert!(!done_text.contains("captured message"), "{done_text}");
    }

    /// A fold must be readable as a fold, from the log alone.
    ///
    /// Reported 2026-09-08 by mixpeek-frustrations and, independently, by
    /// AF-634 (ts-gke, 19 cards and 21+ notifications in one night). A capture
    /// shell is amux's record of an inbound MESSAGE. Discarding one is tidying,
    /// not dropping a request, and the sentence must not read as the latter to
    /// the person who sent the message.
    #[test]
    fn a_discarded_capture_is_not_described_as_a_dropped_request() {
        let cap = |creator: &str, desc: &str, status: &str| {
            let mut r = IssueRow {
                creator: creator.into(),
                desc: desc.into(),
                status: status.into(),
                ..Default::default()
            };
            r.id = "X-1".into();
            r
        };

        // THE PREDICATE. Both halves are required: amux minted it AND it carries
        // the prompt marker. Either alone catches real work.
        assert!(is_capture_shell(&cap(
            "amux",
            "**Prompt:** hello",
            "discarded"
        )));
        assert!(
            !is_capture_shell(&cap("some-lane", "**Prompt:** hello", "discarded")),
            "a LANE that happens to paste a prompt marker is carding real work"
        );
        assert!(
            !is_capture_shell(&cap("amux", "Fix the parser", "discarded")),
            "an amux-minted card with no prompt marker is not a capture"
        );
        // Leading whitespace must not defeat it: the marker is written by a
        // formatter, not by hand.
        assert!(is_capture_shell(&cap(
            "amux",
            "\n  **Prompt:** hi",
            "discarded"
        )));
    }

    /// AMUX-4677: a captured message whose FIRST LINE is an `ASK` naming a card
    /// is a delegation, so it stops being a shell and its sender stops being
    /// told nothing was asked of the lane.
    ///
    /// Reported by mixpeek-finances with MG-1786, whose prompt opens
    /// `ASK (owner, resumed you for this): pick up MF-1165`. mixpeek-general
    /// picked MF-1165 up and discarded the duplicate envelope, and the terminal
    /// callback still told the sender "Nothing was requested of this lane and
    /// nothing is owed". AF-634 added that sentence for tidied chatter, and the
    /// sender of a hand-off reads it as their request being dropped.
    /// `amux board request` parks its card on the SENDER's board (AMUX-4653),
    /// so a message is the path a lane actually has for handing work over.
    ///
    /// Both directions, because the risk here IS the fix: a lower-case "ask",
    /// the word in a body, an id on the second line and an ask naming no card
    /// all stay shells.
    #[test]
    fn a_first_line_ask_naming_a_card_is_a_request_not_a_shell() {
        // The receipt, through its first newline.
        const RECEIPT: &str = "**Prompt:** ASK (owner, resumed you for this): pick up MF-1165 on \
the finances board, WS5 of epic MF-1168.\nThe bar the owner set 2026-09-15: ONE COMMAND deploys \
everything to a clean machine.";
        assert!(
            capture_is_delegated_ask(RECEIPT),
            "the shape this card exists for"
        );

        for (desc, why) in [
            (
                "**Prompt:** ask (owner): pick up MF-1165",
                "lower-case ask is prose, not a marker",
            ),
            (
                "**Prompt:** landed 3f79021a; say the word if you want me to ask about MF-1165",
                "the word ask inside a body is the over-firing this must not do",
            ),
            (
                "**Prompt:** ASK below\nthe card is MF-1165",
                "the id has to be on the same line as the ask",
            ),
            (
                "**Prompt:** ASK: can you look at the retry loop",
                "an ask naming no card",
            ),
            (
                "**Prompt:** ASK (finances): pick up the docker bundle",
                "a subject but no id",
            ),
            (
                "ASK (finances): pick up MF-1165",
                "not a capture envelope at all",
            ),
        ] {
            assert!(!capture_is_delegated_ask(desc), "{why}: {desc}");
        }

        // And the rendered sentence, which is what the sender actually read.
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        let add = |id: &str, desc: &str| {
            conn.execute(
                "INSERT INTO issues (id, title, status, type, created, updated, creator, \"desc\")
                 VALUES (?1, ?2, 'discarded', 'code', ?3, ?3, 'amux', ?4)",
                rusqlite::params![id, format!("t {id}"), 1_760_000_000.0_f64, desc],
            )
            .expect("insert");
            get_issue(&conn, id).expect("read").expect("row")
        };

        let ask = add("C-ASK", RECEIPT);
        assert!(!is_capture_shell(&ask), "a delegation is a unit of work");
        let (text, _) = terminal_summary(&conn, &ask, "doing").expect("summary");
        assert!(
            !text.contains("nothing is owed"),
            "the sentence mixpeek-finances read as their hand-off being dropped: {text}"
        );
        assert!(!text.contains("captured message"), "{text}");

        // THE DISCRIMINATION. Tidied chatter keeps AF-634's sentence, and if it
        // did not this cell would pass on a predicate that had simply stopped
        // recognising captures at all.
        let chatter = add(
            "C-CHAT",
            "**Prompt:** landed 3f79021a, ask me if you want MF-1165 next",
        );
        assert!(is_capture_shell(&chatter), "chatter is still a shell");
        let (chat_text, _) = terminal_summary(&conn, &chatter, "doing").expect("summary");
        assert!(chat_text.contains("nothing is owed"), "{chat_text}");
    }

    /// AMUX-4697: `capture_shell_sql` and `is_capture_shell` must select the
    /// same rows, or a count and a dispatch list differ by rows nobody can name.
    ///
    /// Runs BOTH over the same fixtures rather than asserting each separately,
    /// which is the only arrangement that can catch a drift: two independent
    /// assertions both stay green while the predicates diverge.
    #[test]
    fn execution_retirement_keeps_runtime_verification_and_dependency_failure_distinct() {
        assert!(!execution_is_terminal("done", "code"));
        assert!(execution_is_terminal("done", "chore"));
        assert!(execution_is_terminal("verified", "code"));
        for status in ["discarded", "quarantined"] {
            assert!(execution_is_terminal(status, "code"));
            assert!(!dependency_is_resolved(status, "code"));
        }
        for status in ["backlog", "todo", "review", "doing", "unknown"] {
            assert!(!execution_is_terminal(status, "code"));
        }
    }

    #[test]
    fn structured_capture_releases_only_the_delivery_marker() {
        let conn = crate::db::migrate::test_memdb();
        for (i, hold) in [
            "Already delivered owner follow-up; claim explicitly when switching work",
            "budget approval pending",
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("HOLD-{i}");
            conn.execute("INSERT INTO issues(id,title,desc,status,creator,created,updated,next_action,acceptance_criteria,source_ref) VALUES (?1,'Reproduce bug','**Prompt:** fix this','backlog','amux',1,1,'Run regression','[\"Regression passes\"]',?2)", rusqlite::params![id, hold]).unwrap();
            let mut row = get_issue(&conn, &id).unwrap().unwrap();
            save_patched(&conn, &mut row).unwrap();
            assert_eq!(
                row.source_ref.as_deref(),
                if i == 0 { None } else { Some(hold) }
            );
            assert_eq!(
                get_issue(&conn, &id).unwrap().unwrap().source_ref,
                row.source_ref
            );
        }
    }

    #[test]
    fn retained_prompt_provenance_does_not_make_structured_work_a_shell() {
        let conn = crate::db::migrate::test_memdb();
        for (i, (action, criteria, expected)) in [
            (
                "Run the reproduction",
                r#"["Regression no longer reproduces"]"#,
                false,
            ),
            (
                "Run the reproduction",
                r#""Regression no longer reproduces""#,
                false,
            ),
            ("Run the reproduction", r#"" \t\n\u2003""#, true),
            ("", r#""Regression no longer reproduces""#, true),
            ("", r#"["Regression no longer reproduces"]"#, true),
            ("Run the reproduction", "[]", true),
            ("Run the reproduction", r#"[" ", null, 1]"#, true),
            ("Run the reproduction", "broken json", true),
            ("Run the reproduction", r#"{"gate":"done"}"#, true),
            ("\u{2003}", r#"["done"]"#, true),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("INTAKE-{i}");
            conn.execute("INSERT INTO issues(id,title,desc,status,creator,created,updated,next_action,acceptance_criteria) VALUES (?1,'Reproduce bug','**Prompt:** fix this','backlog','amux',1,1,?2,?3)", rusqlite::params![id, action, criteria]).unwrap();
            let row = get_issue(&conn, &id).unwrap().unwrap();
            let sql: bool = conn
                .query_row(
                    &format!("SELECT {} FROM issues i WHERE id=?1", capture_shell_sql()),
                    [&id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(is_capture_shell(&row), expected, "Rust: {id}");
            assert_eq!(sql, expected, "SQL: {id}");
        }
    }

    #[test]
    fn the_sql_predicate_and_the_rust_one_select_the_same_rows() {
        // The REAL schema via the migration chain, not a hand-rolled four-column
        // stand-in. `tests/schema_fixtures.rs` caught the stand-in and it was
        // right to: this cell claims the SQL predicate selects the same rows as
        // the Rust one, and a fixture whose `issues` differs from production
        // cannot support that claim about production.
        let conn = crate::db::migrate::test_memdb();
        // Each case is (id, creator, desc) with the answer the Rust predicate
        // gives, including the whitespace shapes a formatter can emit.
        let cases = [
            ("C-1", "amux", "**Prompt:** hello"),
            ("C-2", "some-lane", "**Prompt:** hello"),
            ("C-3", "amux", "Fix the parser"),
            ("C-4", "amux", "\n  **Prompt:** hi"),
            ("C-5", "amux", "   **Prompt:** spaces first"),
            ("C-6", "amux", "\t**Prompt:** tab first"),
            ("C-7", "amux", "\r\n**Prompt:** crlf first"),
            ("C-8", "amux", "text then **Prompt:** later"),
            ("C-9", "amux", ""),
            // AMUX-4677's carve-out, on both sides of every clause it added.
            // Ids sort after C-9 on purpose: the comparison below is ordered,
            // and SQLite's BINARY collation puts "C-10" between "C-1" and "C-2".
            (
                "C-A1",
                "amux",
                "**Prompt:** ASK (owner, resumed you for this): pick up MF-1165 now\nmore",
            ),
            ("C-A2", "amux", "**Prompt:** ask me about MF-1165"),
            ("C-A3", "amux", "**Prompt:** ASK below\nthe card is MF-1165"),
            ("C-A4", "amux", "**Prompt:** ASK: look at the retry loop"),
            ("C-A5", "amux", "**Prompt:**ASK (x): pick up MF-1165"),
            ("C-A6", "amux", "\n  **Prompt:**   ASK (x): pick up MF-1165"),
        ];
        // Every NOT NULL column the real schema carries. The hand-rolled
        // four-column stand-in this replaced did not have them, which is the
        // second thing the fixture guard was protecting: a narrow fixture
        // accepts inserts production would reject.
        for (id, creator, desc) in cases {
            conn.execute(
                "INSERT INTO issues (id,title,desc,status,creator,created,updated,owner_type, \
                                     pinned,pos,notified,type,archived,rev,version,lease_generation) \
                 VALUES (?1,?1,?2,'backlog',?3,1,1,'agent',0,0,0,'code',0,1,1,0)",
                rusqlite::params![id, desc, creator],
            )
            .expect("insert");
        }
        let sql_says: Vec<String> = conn
            .prepare(&format!(
                "SELECT i.id FROM issues i WHERE {} ORDER BY i.id",
                capture_shell_sql()
            ))
            .expect("prepare")
            .query_map([], |r| r.get::<_, String>(0))
            .expect("query")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("rows");
        let rust_says: Vec<String> = cases
            .iter()
            .filter(|(_, creator, desc)| {
                let mut r = IssueRow {
                    creator: (*creator).into(),
                    desc: (*desc).into(),
                    status: "backlog".into(),
                    ..Default::default()
                };
                r.id = "x".into();
                is_capture_shell(&r)
            })
            .map(|(id, _, _)| (*id).to_string())
            .collect();
        assert_eq!(
            sql_says, rust_says,
            "the two predicates must agree row for row"
        );
        // POSITIVE CONTROL: if this were empty both sides would agree
        // vacuously, which is the most reassuring output a dead check produces.
        assert!(
            rust_says.len() >= 4,
            "the fixtures must actually contain capture shells; got {rust_says:?}"
        );
    }

    /// AF-616: a fold the SERVER guessed must not read like one a lane
    /// DECLARED. Both paths write `capture folded into <ID>`; only the
    /// adjacency-chosen one carries the marker.
    #[test]
    fn an_inferred_fold_target_is_distinguishable_from_a_declared_one() {
        assert_eq!(
            folded_into_detail(Some("capture folded into AF-615 [inferred]")),
            Some(("AF-615".to_string(), true)),
            "the auto-fold path guessed this target and must say so"
        );
        assert_eq!(
            folded_into_detail(Some("capture folded into AF-615")),
            Some(("AF-615".to_string(), false)),
            "a lane naming its own target with --folded-into is an assertion"
        );

        // THE COMPATIBILITY GUARANTEE. The marker sits after the id, so every
        // existing caller of `folded_into` parses the same id either way. Without
        // this, adding provenance would silently retarget every fold to `AF-615`
        // plus a suffix, which is the AF-615" bug this parser already carries a
        // regression test for.
        assert_eq!(
            folded_into(Some("capture folded into AF-615 [inferred]")),
            Some("AF-615".to_string()),
            "the marker must not become part of the id"
        );

        // ENTRIES WRITTEN BEFORE THIS EXISTED read as declared, which is the safe
        // direction: they predate the distinction and most were peer folds. An
        // absent marker must never be reported as an inference.
        assert_eq!(
            folded_into_detail(Some("`12:01` amux: capture folded into AF-604")),
            Some(("AF-604".to_string(), false))
        );

        // The marker alone is not a fold, and must not BECOME the target. The
        // first cut parsed this as a fold into a card named `[inferred`, with
        // the `]` eaten by the punctuation trim.
        assert_eq!(folded_into_detail(Some("[inferred]")), None);
        assert_eq!(
            folded_into_detail(Some("capture folded into  [inferred]")),
            None,
            "a fold that names no target names nothing, marker or not"
        );
    }

    /// mixpeek-cicd: five capture shells across two lanes whose terminal
    /// summary said "discarded ... not supplied ... not recorded ... none
    /// recorded", which is the wording a genuinely dropped request produces.
    /// Each had in fact been folded into real cards, and the fold target was
    /// printed on the summary's own Actions line while it said so.
    #[test]
    fn a_folded_capture_is_distinguishable_from_a_dropped_one() {
        // The server-authored line (api::board writes exactly this).
        assert_eq!(
            folded_into(Some("claimed\ncapture folded into MS-1370\n")),
            Some("MS-1370".to_string())
        );
        // Timestamp/backtick prefixes are how the log actually renders.
        assert_eq!(
            folded_into(Some("`12:01` amux: capture folded into AF-604")),
            Some("AF-604".to_string())
        );
        // Trailing punctuation must not become part of the id.
        assert_eq!(
            folded_into(Some("capture folded into MS-1370.")),
            Some("MS-1370".to_string())
        );
        // The LAST fold wins, so a re-fold is not reported at its first target.
        assert_eq!(
            folded_into(Some("capture folded into A-1\ncapture folded into A-2")),
            Some("A-2".to_string())
        );

        // CONTROLS. Without these, a helper returning Some(..) unconditionally
        // passes everything above, and every discarded card would claim a fold.
        assert_eq!(folded_into(None), None);
        assert_eq!(folded_into(Some("")), None);
        assert_eq!(
            folded_into(Some("discarded: duplicate of MS-1370")),
            None,
            "an ordinary discard is not a fold"
        );
        assert_eq!(
            folded_into(Some("capture folded into ")),
            None,
            "a fold with no target names nothing"
        );

        // THE LIVE SPECIMEN, caught by a callback within the hour of shipping
        // the first cut. An outcome note DISCUSSING this fix is embedded in the
        // card's STATUS entry; matching it produced the target `AF-615"` and a
        // callback reading `folded this capture into AF-615"`.
        let quoting = "`17:31` STATUS (board): Final outcome: discarded (from doing). \
                       Their fix reads a server-authored \"capture folded into <ID>\" line, \
                       and its own Actions line read \"capture folded into AF-615\", so";
        assert_eq!(
            folded_into(Some(quoting)),
            None,
            "prose QUOTING the marker is not a fold"
        );

        // And the real entry still matches with that attribution prefix present.
        assert_eq!(
            folded_into(Some(
                "`17:31` amux-frustrations: capture folded into AF-615"
            )),
            Some("AF-615".to_string())
        );
        // A stray quote on a REAL fold line must not become part of the id.
        assert_eq!(
            folded_into(Some("capture folded into AF-615\"")),
            Some("AF-615".to_string())
        );
    }

    /// One test for the whole ladder rather than five, because the property is
    /// a mapping and the interesting failure is two rungs agreeing when they
    /// should differ.
    #[test]
    fn the_gate_source_names_the_tier_that_won_at_every_rung() {
        // TYPE DEFAULT — nothing configured anywhere.
        let c = conn_with(None, None);
        add_session_gates(&c);
        let (_, src) = effective_gate_with_source(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&[]),
        );
        assert_eq!(src, GateSource::TypeDefault);
        assert!(
            src.retype_would_help(),
            "the type default is the ONE rung retyping moves"
        );
        assert!(src.explain().contains("TYPE"), "{}", src.explain());

        // COLUMN — an operator-authored gate on the status itself.
        let c = conn_with(Some(r#"["Global column rule"]"#), Some(1));
        add_session_gates(&c);
        let (g, src) = effective_gate_with_source(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&[]),
        );
        assert_eq!(g, vec!["Global column rule"]);
        assert_eq!(src, GateSource::Column);
        assert!(
            !src.retype_would_help(),
            "retyping cannot clear a column gate"
        );

        // GROUP — the worker has none, a group does. This rung and the next are
        // the ones the mutation proved uncovered.
        let c = conn_with(None, None);
        add_session_gates(&c);
        scope_gate(&c, "group:ops", "done", r#"["Group rule"]"#);
        let (g, src) = effective_gate_with_source(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&["ops"]),
        );
        assert_eq!(g, vec!["Group rule"]);
        assert_eq!(src, GateSource::Group("ops".into()));
        assert!(
            !src.retype_would_help(),
            "a GROUP gate ignores the item type: {}",
            src.explain()
        );
        assert!(src.explain().contains("GROUP scope"), "{}", src.explain());
        assert!(
            src.explain().contains("session-gates"),
            "point at the endpoint that answers it: {}",
            src.explain()
        );

        // WORKER — beats the group, and names the worker so the reader can go
        // look. This is TSPIN-2053's shape exactly.
        scope_gate(&c, "backend", "done", r#"["Worker rule"]"#);
        let (g, src) = effective_gate_with_source(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&["ops"]),
        );
        assert_eq!(g, vec!["Worker rule"]);
        assert_eq!(src, GateSource::Worker("backend".into()));
        assert!(
            !src.retype_would_help(),
            "a WORKER gate ignores the item type: {}",
            src.explain()
        );
        assert!(
            src.explain().contains("`backend`"),
            "name the worker, or the reader cannot go look: {}",
            src.explain()
        );

        // CARD — beats everything above it.
        let (g, src) = effective_gate_with_source(
            &c,
            &row_for("backend", "code", Some(r#"["Only this card"]"#)),
            TaskStatus::Done,
            &groups(&["ops"]),
        );
        assert_eq!(g, vec!["Only this card"]);
        assert_eq!(src, GateSource::Card);
        assert!(!src.retype_would_help());

        // AND THE DISCRIMINATOR THE MUTATION EXPOSED: exactly one rung says yes.
        // Asserted as a set so a future rung cannot be added silently on the
        // wrong side of it.
        let yes = [
            GateSource::Card,
            GateSource::Worker("w".into()),
            GateSource::Group("g".into()),
            GateSource::Column,
            GateSource::TypeDefault,
        ]
        .iter()
        .filter(|s| s.retype_would_help())
        .count();
        assert_eq!(yes, 1, "retyping moves the type default and nothing else");
    }

    /// The whole ladder in one specimen: worker, group and global all
    /// configured, worker wins ("worker takes priority over all").
    #[test]
    fn a_worker_gate_beats_group_and_global() {
        let c = conn_with(Some(r#"["Global column rule"]"#), Some(1));
        add_session_gates(&c);
        scope_gate(&c, "backend", "done", r#"["Worker rule"]"#);
        scope_gate(&c, "group:ops", "done", r#"["Group rule"]"#);
        let got = effective_gate_scoped(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&["ops"]),
        );
        assert_eq!(got, vec!["Worker rule"]);
    }

    #[test]
    fn a_group_gate_applies_when_the_worker_has_none_and_beats_global() {
        let c = conn_with(Some(r#"["Global column rule"]"#), Some(1));
        add_session_gates(&c);
        scope_gate(&c, "group:ops", "done", r#"["Group rule"]"#);
        let got = effective_gate_scoped(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&["ops"]),
        );
        assert_eq!(got, vec!["Group rule"]);
    }

    /// AF-570. An ADDITIVE scoped gate unions with the type default instead of
    /// replacing it, and one WITHOUT the marker still replaces.
    ///
    /// Three cells, and the third is the one that matters. amux-cloud pointed out
    /// that asserting only the two additive outcomes proves the OUTCOME and not
    /// that the flag is READ: if the union were hardcoded, both additive cells
    /// still pass, because that is what group:amux wants anyway, while every
    /// gate in the fleet that never opted in silently flips to union. The
    /// replace-when-unset cell is what guarantees no other group moved.
    ///
    /// Cell 2 is amux-cloud's "test the type you did NOT set out to change": the
    /// case this feature exists for is `investigation`, so `code` is where a
    /// mistake would hide. Setting the group gate to the peer criteria alone,
    /// under the replacement semantics this replaces, silently drops
    /// "Confirmed working in prod" from every code card.
    #[test]
    fn an_additive_scoped_gate_unions_with_the_type_default_and_a_plain_one_replaces() {
        let peer = r#"["@additive","Peer-reviewed by a DIFFERENT worker","That peer verified it themselves"]"#;

        // CELL 1: the type this was built for. It gains a truthful bar it can
        // actually satisfy, plus the peer criteria.
        let c = conn_with(None, None);
        add_session_gates(&c);
        scope_gate(&c, "group:amux", "verified", peer);
        let inv = effective_gate_scoped(
            &c,
            &row_for("amux-frustrations", "investigation", None),
            TaskStatus::Verified,
            &groups(&["amux"]),
        );
        assert!(
            inv.iter().any(|g| g == "Outcome confirmed to still hold"),
            "an investigation must keep its own type bar: {inv:?}"
        );
        assert!(
            inv.iter().any(|g| g.starts_with("Peer-reviewed")),
            "and still carry the group peer criteria: {inv:?}"
        );

        // CELL 2: the type NOT being changed. This is where the regression hides.
        let code = effective_gate_scoped(
            &c,
            &row_for("amux-frustrations", "code", None),
            TaskStatus::Verified,
            &groups(&["amux"]),
        );
        for want in [
            "Deployed to prod (if this card has no deployment target, note why)",
            "Confirmed working in prod (if this card has no deployment target, note why)",
            "Zero regressions",
        ] {
            assert!(
                code.iter().any(|g| g == want),
                "code must NOT lose {want:?} to the group gate: {code:?}"
            );
        }
        assert!(
            code.iter().any(|g| g.starts_with("Peer-reviewed")),
            "and code still answers to the group peer criteria: {code:?}"
        );

        // CELL 3: NO marker, so replacement is unchanged. Without this cell a
        // hardcoded union passes cells 1 and 2 while moving every gate in the
        // fleet that never opted in.
        let c2 = conn_with(None, None);
        add_session_gates(&c2);
        scope_gate(&c2, "group:ops", "verified", r#"["Ops rule"]"#);
        let plain = effective_gate_scoped(
            &c2,
            &row_for("backend", "code", None),
            TaskStatus::Verified,
            &groups(&["ops"]),
        );
        assert_eq!(
            plain,
            vec!["Ops rule"],
            "a gate WITHOUT the marker must still REPLACE the type default: {plain:?}"
        );

        // CELL 4: the marker is a directive, never a criterion. Nobody should be
        // asked to acknowledge "@additive", and a gate of only the marker holds
        // no rule, so it must not win its tier with an empty list (which reads as
        // no gate and opens the transition).
        assert!(
            !inv.iter().any(|g| g == GATE_ADDITIVE_MARKER),
            "the marker must not surface as a criterion: {inv:?}"
        );
        let c3 = conn_with(None, None);
        add_session_gates(&c3);
        scope_gate(&c3, "group:amux", "verified", r#"["@additive"]"#);
        let only_marker = effective_gate_scoped(
            &c3,
            &row_for("amux-frustrations", "code", None),
            TaskStatus::Verified,
            &groups(&["amux"]),
        );
        assert!(
            only_marker
                .iter()
                .any(|g| g == "Confirmed working in prod (if this card has no deployment target, note why)"),
            "a marker-only gate holds no rule and must fall through, not open the gate: {only_marker:?}"
        );
    }

    /// AF-393. The column tier (`statuses.gate_custom`) is the fleet-wide
    /// default and, until this fix, could only REPLACE each type's own
    /// criteria — worker and group already had the additive escape hatch
    /// (AF-570) but the tier every card falls back to when no scope has an
    /// opinion did not. Same three cells as the worker/group test above, for
    /// the same reason: a hardcoded union would pass the additive cells
    /// without proving the flag is read, and cell 2 is where a fleet-wide
    /// gate quietly overwriting a type's own bar would hide.
    #[test]
    fn an_additive_column_gate_unions_with_the_type_default_and_a_plain_one_replaces() {
        let peer = r#"["@additive","Peer-reviewed by a DIFFERENT worker","That peer verified it themselves"]"#;

        // CELL 1: an investigation card, no worker/group gate at all, must
        // still gain the column's peer criteria on top of its own type bar.
        let c = conn_with_verified(Some(peer), Some(1));
        add_session_gates(&c);
        let inv = effective_gate_scoped(
            &c,
            &row_for("amux-frustrations", "investigation", None),
            TaskStatus::Verified,
            &groups(&[]),
        );
        assert!(
            inv.iter().any(|g| g == "Outcome confirmed to still hold"),
            "an investigation must keep its own type bar under an additive column gate: {inv:?}"
        );
        assert!(
            inv.iter().any(|g| g.starts_with("Peer-reviewed")),
            "and still carry the column's peer criteria: {inv:?}"
        );

        // CELL 2: a code card must NOT lose its own criteria to the same
        // fleet-wide column gate.
        let code = effective_gate_scoped(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Verified,
            &groups(&[]),
        );
        for want in [
            "Deployed to prod (if this card has no deployment target, note why)",
            "Confirmed working in prod (if this card has no deployment target, note why)",
            "Zero regressions",
        ] {
            assert!(
                code.iter().any(|g| g == want),
                "code must NOT lose {want:?} to an additive column gate: {code:?}"
            );
        }
        assert!(
            code.iter().any(|g| g.starts_with("Peer-reviewed")),
            "and code still answers to the column's peer criteria: {code:?}"
        );

        // CELL 3: NO marker, so replacement is unchanged — the column tier's
        // pre-existing behaviour for every gate that never opts in.
        let c2 = conn_with_verified(Some(r#"["Column rule"]"#), Some(1));
        add_session_gates(&c2);
        let plain = effective_gate_scoped(
            &c2,
            &row_for("backend", "code", None),
            TaskStatus::Verified,
            &groups(&[]),
        );
        assert_eq!(
            plain,
            vec!["Column rule"],
            "a column gate WITHOUT the marker must still REPLACE the type default: {plain:?}"
        );

        // CELL 4: the marker is a directive, never a criterion, and a
        // marker-only column gate holds no rule so it must fall through to
        // the type default rather than opening the transition.
        assert!(
            !inv.iter().any(|g| g == GATE_ADDITIVE_MARKER),
            "the marker must not surface as a criterion: {inv:?}"
        );
        let c3 = conn_with_verified(Some(r#"["@additive"]"#), Some(1));
        add_session_gates(&c3);
        let only_marker = effective_gate_scoped(
            &c3,
            &row_for("backend", "code", None),
            TaskStatus::Verified,
            &groups(&[]),
        );
        assert!(
            only_marker
                .iter()
                .any(|g| g == "Confirmed working in prod (if this card has no deployment target, note why)"),
            "a marker-only column gate holds no rule and must fall through, not open the gate: {only_marker:?}"
        );
    }

    /// A worker in several groups answers to ALL of them: union, in sorted
    /// group order, deduplicated — deterministic however the fleet is tagged.
    #[test]
    fn multiple_groups_union_deterministically() {
        let c = conn_with(None, None);
        add_session_gates(&c);
        scope_gate(&c, "group:ops", "done", r#"["Shared rule","Ops rule"]"#);
        scope_gate(&c, "group:gtm", "done", r#"["Gtm rule","Shared rule"]"#);
        let got = effective_gate_scoped(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&["ops", "gtm"]),
        );
        // BTreeSet iterates sorted: gtm's list first, then ops', dedup on merge.
        assert_eq!(got, vec!["Gtm rule", "Shared rule", "Ops rule"]);
    }

    /// The card's own override is still the most specific thing on the board.
    #[test]
    fn a_card_override_beats_every_scoped_tier() {
        let c = conn_with(None, None);
        add_session_gates(&c);
        scope_gate(&c, "backend", "done", r#"["Worker rule"]"#);
        let got = effective_gate_scoped(
            &c,
            &row_for("backend", "code", Some(r#"["This card only"]"#)),
            TaskStatus::Done,
            &groups(&[]),
        );
        assert_eq!(got, vec!["This card only"]);
    }

    /// UNHAPPY: an empty or malformed scoped row INHERITS the next tier, it
    /// never opens the gate — same fail-closed rule as the column gate. A
    /// worker row of `[]` therefore does not exempt the worker from its
    /// group's bar.
    #[test]
    fn a_malformed_or_empty_scoped_row_inherits_not_opens() {
        for bad in ["not json", "[]", r#"["","  "]"#] {
            let c = conn_with(None, None);
            add_session_gates(&c);
            scope_gate(&c, "backend", "done", bad);
            scope_gate(&c, "group:ops", "done", r#"["Group rule"]"#);
            let got = effective_gate_scoped(
                &c,
                &row_for("backend", "code", None),
                TaskStatus::Done,
                &groups(&["ops"]),
            );
            assert_eq!(
                got,
                vec!["Group rule"],
                "worker row {bad:?} must inherit the group tier"
            );
        }
    }

    /// UNHAPPY: a DB without the session_gates table (predates AMUX-2599)
    /// must neither panic nor open the gate — the ladder continues below.
    #[test]
    fn a_missing_session_gates_table_inherits_the_global_tier() {
        let c = conn_with(Some(r#"["Global column rule"]"#), Some(1));
        let got = effective_gate_scoped(
            &c,
            &row_for("backend", "code", None),
            TaskStatus::Done,
            &groups(&["ops"]),
        );
        assert_eq!(got, vec!["Global column rule"]);
    }

    /// A sessionless card (no owner lane) skips the scoped tiers entirely —
    /// there is no worker or group to scope to.
    #[test]
    fn a_sessionless_card_uses_the_global_ladder() {
        let c = conn_with(None, None);
        add_session_gates(&c);
        scope_gate(&c, "group:ops", "done", r#"["Group rule"]"#);
        let got =
            effective_gate_scoped(&c, &row("code", None), TaskStatus::Done, &groups(&["ops"]));
        assert_eq!(got, default_gates_for("code", TaskStatus::Done));
    }

    /// Every "cannot tell" answer must fall back to the defaults, NEVER to an
    /// empty gate — an empty gate means NO gate, so a malformed row would
    /// silently open the strictest transitions on the board.
    #[test]
    fn malformed_or_empty_configuration_never_reads_as_permission() {
        for bad in [Some("not json"), Some("[]"), Some(r#"["","  "]"#), None] {
            let c = conn_with(bad, Some(1));
            let got = effective_gate_configured(&c, &row("code", None), TaskStatus::Done);
            assert_eq!(
                got,
                default_gates_for("code", TaskStatus::Done),
                "input {bad:?} must fall back to defaults, not open the gate"
            );
            assert!(!got.is_empty(), "input {bad:?} produced an EMPTY gate");
        }
    }

    /// A missing `statuses` table (a DB that predates the column editor) must
    /// not panic or open the gate.
    #[test]
    fn a_db_without_the_statuses_table_falls_back_quietly() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        let got = effective_gate_configured(&c, &row("code", None), TaskStatus::Done);
        assert_eq!(got, default_gates_for("code", TaskStatus::Done));
    }
}

#[cfg(test)]
mod dependency_owner_tests {
    use super::*;

    #[test]
    fn opted_in_hub_owns_edges_across_executors_but_never_isolated_or_foreign_workers() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        for (lane, hub, extra) in [("hub", "hub", ""), ("a", "hub", ""), ("b", "hub", ""), ("foreign", "foreign", ""), ("isolated", "hub", "CC_ISOLATED=1\n")] {
            std::fs::write(home.path().join(format!("sessions/{lane}.env")), format!("AMUX_CONTRACT_DONE=1\nAMUX_CONTRACT_HUB={hub}\n{extra}")).unwrap();
        }
        assert_eq!(BoardOwner::new(Some("a")), BoardOwner::Orchestration("hub".into()));
        assert_eq!(BoardOwner::new(Some("a")), BoardOwner::new(Some("b")));
        for lane in ["foreign", "isolated", "plain"] {
            assert_ne!(BoardOwner::new(Some(lane)), BoardOwner::new(Some("a")));
        }
        let store = crate::db::Store::open(&home.path().join("db")).unwrap();
        store.write(|conn| {
            conn.execute("INSERT INTO issues(id,title,status,session,depends_on,created,updated) VALUES('P','Parent','backlog','hub','[\"D\"]',1,1),('D','Dependency','backlog','a','[]',1,1)", [])?;
            let mut dep = get_issue(conn, "D")?.unwrap();
            dep.session = Some("b".into());
            save_patched(conn, &mut dep)?;
            for target in ["isolated", "foreign", "plain"] {
                dep.session = Some(target.into());
                assert!(save_patched(conn, &mut dep).is_err(), "incoming edge prevents move to {target}");
            }
            assert_eq!(get_issue(conn, "D")?.unwrap().session.as_deref(), Some("b"));
            assert_eq!(get_issue(conn, "P")?.unwrap().depends_on, vec!["D"]);
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
    }
}

#[cfg(test)]
mod fix_needs_test_tests {
    use super::*;

    #[test]
    fn a_fix_claim_is_word_bounded() {
        assert!(claims_fix("fix(spend): namespace inherits the org budget", ""));
        assert!(claims_fix("Budget cap", "Fixed at abc123"));
        assert!(claims_fix("GG-9 regression suite", ""));
        assert!(!claims_fix("prefix the fixture names", "added a fixture"));
    }

    #[test]
    fn a_test_file_is_named_by_path_not_by_a_sha_or_url() {
        for yes in [
            "`cd server && pytest server/tests/unit/test_budget.py` -> 3 passed",
            "crates/amux-server/tests/board_api.rs green",
            "ran test_spend_policy.py",
            "web/src/budget.test.ts ok",
            "pkg/cap/cap_test.go",
            "scripts/test-pipeline-bottlenecks-throughput.sh",
            "e2e/board.spec.ts",
        ] {
            assert!(names_test_file(yes), "{yes}");
        }
        for no in [
            "landed at 3054da0b8a1",
            "https://github.com/mixpeek/mixpeek/actions/runs/37395648715",
            "server/shared/billing/namespace_cost_caps.py:498",
            "the tests pass",
        ] {
            assert!(!names_test_file(no), "{no}");
        }
    }
}

#[cfg(test)]
mod needs_you_switch_tests {
    use super::*;

    /// AMUX_NEEDS_YOU=0 (owner, 2026-12-14) closes every approval category in its scope: at the
    /// worker, at a group (via CC_TAGS) or globally, and a worker without it keeps its policy.
    #[test]
    fn needs_you_off_closes_every_category_at_worker_group_and_global_scope() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::create_dir_all(home.path().join("env")).unwrap();
        std::fs::write(home.path().join("sessions/solo.env"), "AMUX_NEEDS_YOU=0\n").unwrap();
        std::fs::write(home.path().join("sessions/member.env"), "CC_TAGS=\"boxes\"\n").unwrap();
        std::fs::write(home.path().join("sessions/other.env"), "CC_TAGS=\"gtm\"\n").unwrap();
        std::fs::write(home.path().join("env/boxes.env"), "AMUX_NEEDS_YOU=off\n").unwrap();
        for lane in ["solo", "member"] {
            assert!(needs_you_off(Some(lane)), "{lane}");
            assert!(approval_types(Some(lane)).is_empty(), "{lane}");
            for kind in ["decision", "budget", "credential"] {
                assert!(!approval_type_allowed(Some(lane), kind), "{lane} {kind}");
            }
        }
        assert!(!needs_you_off(Some("other")), "another group keeps needs-you");
        assert!(approval_type_allowed(Some("other"), "decision"));
        std::fs::write(home.path().join("amux.env"), "AMUX_NEEDS_YOU=0\n").unwrap();
        assert!(needs_you_off(Some("other")), "global turns it off for everyone");
        std::fs::write(home.path().join("sessions/other.env"), "CC_TAGS=\"gtm\"\nAMUX_NEEDS_YOU=1\n").unwrap();
        assert!(!needs_you_off(Some("other")), "a worker's own setting wins over global");
    }
}

#[cfg(test)]
mod declined_detail_tests {
    use super::*;

    #[test]
    fn a_decline_line_is_read_with_or_without_stamp_and_session() {
        assert_eq!(declined_detail(Some("request declined: not mine")).as_deref(), Some("not mine"));
        assert_eq!(declined_detail(Some("`09:20` worker-b: request declined: infra owns it")).as_deref(), Some("infra owns it"));
        assert_eq!(declined_detail(Some("a\n`09:20` request declined: first\n`09:30` request declined: second")).as_deref(),
            Some("second"), "the last decline wins");
    }

    #[test]
    fn prose_quoting_the_marker_is_not_a_decline() {
        assert_eq!(declined_detail(Some("`09:20` STATUS (board): we never wrote request declined: x here")), None);
        assert_eq!(declined_detail(Some("request declined:   ")), None, "a decline with no reason is not one");
        assert_eq!(declined_detail(None), None);
    }
}
