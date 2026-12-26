//! The rust/python boundary REGISTRY — and, post-cutover, the standing proof
//! that nothing proxies any more.
//!
//! **The boundary is a TABLE, not archaeology** (AMUX-2597: "there needs to be
//! a clear separation between the two servers"). [`PROXIED_FAMILIES`] is that
//! table; it is EMPTY (AMUX-2608 cut the last row, `/api/scope`) and
//! `tests/proxy_composition.rs` fails the build if a row reappears. Runtime
//! view: `GET /api/debug/boundary` — ethos rule 4, the separation must be
//! enumerable where people already look. Full matrix:
//! docs/rust-migration/server-boundary.md.
//!
//! **The forwarding machinery is GONE (AMUX-2906), and it is not coming back.**
//! It was kept after the last cutover "for a future row". Two facts retired
//! that rationale:
//!
//! 1. The Python server was DELETED at 792ce1f. CLAUDE.md is explicit — do not
//!    resurrect it or add anything that depends on it — so there is no future
//!    row for the machinery to serve.
//! 2. Worse, it had become actively dangerous. `py_base()` defaulted to
//!    localhost on the RETIRED legacy port — which, since the cutover, is THIS
//!    SAME PROCESS answering on its compatibility bind (verified: identical
//!    `pid` and `build` on the retired port and the canonical one). A
//!    `Namespace` row would therefore have forwarded a request to ourselves,
//!    re-entered the same passthrough, and looped — every hop holding a 600s
//!    reqwest timeout and an unbounded buffered body in RAM. Machinery that
//!    would hang the server is not machinery a future row "needs".
//!
//! `crates/amux-server/tests/legacy_port_guard.rs` had already reasoned to the
//! same conclusion in its allowlist ("this default is unreachable; it dies with
//! the module") and its `allowlist_rows_are_live_and_reasoned` check enforces
//! it: the row is now gone because the literal is.
//!
//! Git history has the forwarder (buffered bodies for Python's
//! `Content-Length`-only reader, a hop-by-hop header denylist, the
//! `x-amux-answered-by: python-proxy` stamp) if a genuine cross-process proxy
//! is ever needed. The transport lesson worth keeping — why a passthrough must
//! use explicit routes rather than `.fallback()` — moved to the SPA catch-all
//! in mod.rs, which is where it stays true.

use serde_json::json;

/// One endpoint family the Python server owns. Retained as the type of the
/// (empty, and permanently empty) [`PROXIED_FAMILIES`] table so
/// `/api/debug/boundary` and `tests/proxy_composition.rs` keep a shape to
/// report on.
pub struct ProxiedFamily {
    pub family: &'static str,
    pub why: &'static str,
    pub exit: &'static str,
}

/// Everything that still proxies, in one place. Runtime view:
/// `GET /api/debug/boundary`. Doc: docs/rust-migration/server-boundary.md.
///
/// **EMPTY, and it MUST stay empty (AMUX-2608).** `/api/scope` was the last
/// row; its native port (api/scope.rs) retired it. There is no forwarder left
/// to mount a row against (see the module doc), so re-proxying is now a
/// deliberate build-it-again decision rather than a table edit — which is the
/// correct cost for resurrecting a boundary the cutover removed.
pub const PROXIED_FAMILIES: &[ProxiedFamily] = &[];

/// The RUST-NATIVE /api families, with one-line notes — the other half of
/// `GET /api/debug/boundary`. Kept adjacent to [`PROXIED_FAMILIES`] so the
/// boundary reads as one file; `tests/proxy_composition.rs` cross-checks this
/// list against the routes mod.rs actually mounts (a view must share the
/// predicate of the mechanism it describes — ethos rule 1).
pub const NATIVE_FAMILIES: &[(&str, &str)] = &[
    ("/api/brex", "tokenized card issuance, webhook budget checks and credential health; disabled until configured (api/brex.rs)"),
    ("/api/_clear_sw", "service-worker cache reset landing page"),
    ("/api/security", "encryption at rest for connector grants: status, key source, and the owner's decrypt back to plain files (api/at_rest.rs)"),
    ("/api/audit", "one worker's browser verbs, tool calls and API calls as a timeline (api/audit.rs)"),
    ("/api/artifacts", "the documents every worker made (decks, PDFs, pages), by deepest worker folder (api/artifacts.rs)"),
    ("/api/board-groom", "stale board cards per lane, and the grooming turn a worker gets for its own (api/board_groom.rs)"),
    ("/api/social", "publish to social platforms and read each post's results at 24h, 72h and 7d (api/social.rs)"),
    ("/health", "health + build discriminator"),
    // The /api-prefixed alias for the same handler. Lanes guess this path
    // because every sibling diagnostic is under /api/ (2026-08-30 sweep: 20
    // 404s in 24h, hand-typed).
    ("/api/health", "alias of /health; also the /api/health/invariants prefix"),
    ("/manifest.json", "PWA manifest from branding prefs"),
    (
        "/api/_clear_sw",
        "service-worker cleanup landing outside the service worker intercept scope (api/static_files.rs)",
    ),
    (
        "/api/screen",
        "loopback-only screenshot capture (api/screen.rs); native, never proxied — \
         the bytes are of the owner's physical display",
    ),
    ("/api/calendar.ics", "iCal feed"),
    ("/api/sync", "delta sync"),
    ("/api/events", "SSE stream"),
    ("/api/rt", "realtime rooms: one WebSocket per tab multiplexing ephemeral per-resource rooms, SSE + POST fallback (api/rt.rs)"),
    ("/api/board", "board/tasks CRUD, gates, contract"),
    ("/api/pipelines", "every land in flight and finished with its worker, stage and wait, runner capacity, workflows, reconciliation, releases and the year's calendar (api/pipelines.rs)"),
    ("/api/boxes", "amux box records, start, verify, run a command and stop, owner-only actions (api/boxes.rs)"),
    ("/api/board-lifecycle", "durable command decisions and measured planning costs"),
    ("/api/lookup", "explain-selection helper (peek view)"),
    ("/api/tts", "text-to-speech read-aloud synthesis (+ /api/tts/voices)"),
    ("/api/orchestrate", "voice fleet-orchestrator: transcript -> helper-model routing plan (api/orchestrate.rs, AMUX-3074)"),
    ("/api/skin", "resolved skin (terms/colours/tabs) for a worker"),
    ("/api/config", "declarative instance config: export + idempotent apply"),
    ("/api/move", "move bundle: config plus allowlisted data, export and add-only import (api/move_bundle.rs)"),
    // AMUX-2888. Complete: the relay client is ported, so start/stop drive a
    // real tunnel rather than answering the honest 501 they carried while the
    // client was missing.
    ("/api/tunnel", "tunnel client controls: status/start/stop, driving the ported relay in runtime_jobs::tunnel (AMUX-2888)"),
    // ---- Mounted in mod.rs but never declared here, so
    // `every_mounted_api_family_is_claimed_by_the_registry` was RED on main and
    // CI could not go green for anyone. Native like everything else:
    // PROXIED_FAMILIES is empty and Python is deleted, so there is no other
    // value these could take. Found in one pass rather than one per test run —
    // the assert reports only the first offender.
    ("/api/channels", "retired worker channels: 410 naming the Messages ww: conversation"),
    ("/api/client-debug", "SPA debug beacons (write-only, logged)"),
    ("/api/log-search", "grep across session log files"),
    ("/api/memory", "global memory document"),
    ("/api/review", "weekly trends engine + digest markdown"),
    ("/api/scratchpad", "scratchpad expiry setting: retain_days and folder in ~/.amux/scratchpad.json; the storage sweep expires old items (api/scratchpad.rs)"),
    ("/api/workers", "modern worker API (+dead-letters)"),
    (
        "/api/models",
        "typed OpenAI, Claude, and Gemini model catalog shared by provider adapters and every worker picker (api/workers.rs)",
    ),
    ("/api/task-history", "fleet-wide task list for the Tasks tab (api/sessions_legacy.rs task_list)"),
    ("/api/sessions", "python-SHAPE session list (rust-derived) + per-name verbs — peek/send/config/start/stop/… native over the fleet substrate (api/session_verbs.rs, AMUX-2598)"),
    ("/api/idle-workers", "idle stop: each running worker's idle time and holds beside the memory reading, and the owner's stop-the-longest-idle (api/idle_workers.rs)"),
    ("/api/identity", "cloud user + auth-config introspection over server.env/.claude.json (mod.rs)"),
    ("/api/session-renames", "old worker name -> the name it became, so a client holding the old name follows a rename (api/session_verbs.rs session_renames)"),
    ("/api/sessions-git", "bulk {session: {branch, repo}} map for the session cards — REUSES the session list's branch (one answer, not two) and adds repo, one rev-parse per DISTINCT dir, 30s TTL (api/sessions_git.rs, AMUX-2599)"),
    ("/api/offline-origin", "which origin can run a service worker — answers from the TLS dir we ACTUALLY serve, and gives no cert advice on a proxied origin (api/offline_origin.rs, AMUX-2599)"),
    ("/api/git", "POST /api/git/staged-guard — the shared-checkout staged-state guard the installed .git/hooks/amux-staged-guard calls on every commit. UNROUTED from the cutover until 2026-08-09 (405 x ~1,147/hr, swallowed by the hook's fail-open), so the guard was silently off fleet-wide (api/git_guard.rs, AMUX-1730)"),
    ("/api/whatsapp", "WhatsApp from the owner's own account through a linked device: link, status, send (api/whatsapp.rs, bridge/whatsapp_native.rs). Net-new"),
    ("/api/telegram", "Telegram bot connector — outbound send and poll status; chat links are bridge_links (api/telegram.rs, db/telegram.rs, runtime_jobs/telegram_poll.rs). Net-new: python never had this route"),
    ("/api/memories", "memories CRUD"),
    ("/api/messages", "human-message accountability rollup (/api/messages/accountability)"),
    ("/api/schedules", "scheduler CRUD + runs"),
    ("/api/search", "universal FTS5 search over cards (incl. their log lines), messages, memories, workers, journal, schedules + the index's own drift status/reindex (api/search.rs, migration 0013, RR-0110). Net-new: python never had this route"),
    ("/api/why", "provenance explainer — correlates the state-event journal, request log, card log, schedule runs/audit and turn ledger for one entity or a time window; every line cites its table (api/why.rs, RR-0109). Net-new"),
    ("/api/verify", "verification endpoints"),
    ("/api/harness", "production-harness checkpoints, handoffs, budgets, sensors, guides, compilation, ratchet, and health"),
    ("/api/policy", "capability-policy evaluation, exact approvals, and durable decision receipts"),
    ("/api/prefs", "key/value prefs"),
    ("/api/clipboard", "the owner's clipboard history"),
    ("/api/criteria", "gate criteria"),
    ("/api/metrics", "metrics"),
    ("/api/traces", "agent trace archive: list archived transcripts and fetch one (api/traces.rs, runtime_jobs/trace_archive.rs)"),
    ("/api/pinned", "pinned launchers: list, create, edit, delete, launch (api/pinned.rs)"),
    ("/api/file-pins", "file viewer pins for a worker, a group or everyone (api/file_pins.rs)"),
    ("/api/vault", "credential vault entries and form fill (api/vault.rs)"),
    ("/api/chat-delegate", "read-only background jobs a worker's Chat starts on the worker's own provider (api/chat_delegate.rs, AMUX-5432)"),
    ("/api/chatgpt-app", "ChatGPT app connections: approve, deny, revoke (api/chatgpt_app.rs, AMUX-5396)"),
    ("/api/signals", "named clearance signals: a card waits on a name, another lane raises it (api/signals.rs, AMUX-5237)"),
    ("/api/subscriptions", "event subscriptions: an event pattern fires a send, board card, schedule or shell action; plus emit and fire history (api/signals.rs, migration 0130)"),
    ("/api/reclaim", "disk scan, reclaim findings, treemap, quarantine"),
    ("/api/tiering", "storage tiers: watched folders between the Mac and a cold drive by access (api/tiering.rs)"),
    ("/api/recordings", "audio recorder: upload, list, folder config, local transcription (api/recordings.rs)"),
    ("/api/usage", "token usage"),
    ("/api/velocity", "per-worker waste, estimates and projections from task attempts (api/velocity.rs)"),
    ("/api/alert", "owner alerts"),
    ("/api/stats", "daily stats"),
    ("/api/branding", "white-label branding + assets"),
    ("/api/email", "email send/read (gmail api)"),
    ("/api/cal-events", "calendar events CRUD"),
    ("/api/gcal", "Google Calendar: accounts from the Google connector grant, live read and create of events, no local mirror (api/gcal.rs); distinct from /api/cal-events"),
    ("/api/browser", "full browser family: launch/profiles + CDP driver verbs (screenshot/state/action/inspect/navigate/search) against the server-machine Chrome, with durable redacted history in session_events; /agent answers 501 — the session's model drives the native verbs (api/browser.rs, AMUX-2598)"),
    ("/api/computer", "CUA computer-use sandboxes: start/stop/status/screenshot/action per lane, rung 3 of the access ladder (api/computer.rs, AMUX-5300)"),
    ("/api/files", "legacy Files spellings: rooted listing, download and raw-body upload, adapters onto /api/fs, /api/file/raw and the chunked upload (api/files.rs)"),
    ("/api/mdai", "the .mdai computed-file engine; /api/files/mdai/* rewrites here (api/mdai.rs)"),
    ("/api/file", "file VIEWER: payload + raw range streaming + vtt + prepare/transcode with durable media jobs (api/file_viewer.rs)"),
    ("/api/library", "ebook library index — calibre metadata.db / opf scan (api/file_viewer.rs)"),
    ("/api/fs", "SPA Files surface — native port of the python contract (api/fs.rs)"),
    ("/api/ls", "SPA Files browser listing (api/fs.rs)"),
    ("/api/autocomplete", "dir autocomplete (api/fs.rs)"),
    ("/api/upload", "chunked upload protocol (api/upload.rs)"),
    ("/api/uploads", "serving uploaded files (api/upload.rs)"),
    ("/api/versions", "versions kept of a file: list, show, restore (api/versions.rs)"),
    ("/api/doc", "read and edit a text file with others, and who changed what (api/doc_api.rs)"),
    ("/api/record-versions", "versions of a record from the state-events journal: list, restore (api/record_versions.rs)"),
    ("/api/groups", "group list + per-group config (api/groups.rs)"),
    ("/api/tags", "legacy spelling of the group list (api/groups.rs)"),
    ("/api/journal", "journal"),
    ("/api/crm", "contacts/tags/interactions/followups — a PORT of the python contract (api/crm.rs, AMUX-2929). The schema shipped in 0001_baseline and 308 contacts were live the whole time; only the routes were missing, so CLAUDE.md documented a 405 to every session"),
    ("/api/speedtest", "download/upload transfer test — the Metrics tab's speed test, ported (api/speedtest.rs, AMUX-2890)"),
    ("/api/layout-presets", "tab layout presets save/load/delete (api/layout_presets.rs)"),
    ("/api/templates", "worker templates the New Worker modal lists (api/worker_create.rs, AMUX-2871)"),
    ("/api/git-check", "is this dir a git worktree — gates the Worktree checkbox (api/worker_create.rs)"),
    ("/api/git-branches", "existing branches for the create modal's chip row (api/worker_create.rs)"),
    ("/api/worktrees", "old worktrees: what the clean-up job removed or would remove, what it keeps and why, and the saved refs"),
    ("/api/worktree-profiles", "sparse worktree profiles from the repo's scripts/worktree.sh, for the create modal (api/worker_create.rs, AMUX-5341)"),
    ("/api/suggest-branch", "branch-name suggestions; deterministic with no goal text, helper CLI with one (api/worker_create.rs)"),
    ("/api/outcome/plan", "name, directory and groups for a described outcome, from its text and attachments (api/outcome_plan.rs)"),
    ("/api/workspace/plan", "a plan of workers, groups, schedules and cards for a described request, checked against docs/spec/workspace-organization.md; creates nothing (api/workspace_plan.rs)"),
    ("/api/tmux-sessions", "tmux sessions amux does not already own, for Connect (api/worker_create.rs)"),
    ("/api/iterm2", "open iTerm2 panes, for Connect-a-pane (api/worker_create.rs)"),
    ("/api/saved-messages", "peek composer's reusable snippets, per worker (api/saved_messages.rs, AMUX-2871)"),
    ("/api/pull", "self-update button; routes brew/pip installs, allows ahead-only no-op pulls, and refuses shared-checkout edits or non-fast-forward history (api/self_update.rs, AMUX-2891)"),
    ("/api/observability", "Cost tab rollup over token_ledger; does NOT index on request — the periodic job owns that (api/observability.rs, AMUX-2893)"),
    ("/api/habits", "Habits tab state — one JSON array in ~/.amux/habits.json (api/habits.rs, AMUX-2871)"),
    ("/api/scope", "uniform per-capability scope read/write — memory/rules/env/gates/status_mode at global/group/worker, python storage shared byte-for-byte (api/scope.rs, AMUX-2608: the family whose cutover emptied PROXIED_FAMILIES)"),
    ("/api/mcp", "MCP registry — list/import/remove (AMUX-2871)"),
    ("/api/sql", "SQL browser — schema/rows/query, read-only unless write:true"),
    ("/api/pages", "Apps tab: HTML apps backed by a worker and their own SQLite file; sql, ask, version, file, snapshots (api/pages.rs)"),
    ("/api/page-api", "REST endpoints an Apps page serves: its routes, keys, calls and OpenAPI document (api/page_api.rs)"),
    ("/api/access", "who may use an artifact: grants, short-lived tokens and names (api/access.rs)"),
    ("/api/tables", "shared tables: rows any app may open by grant, their history, feed, import, export and undo (api/tables.rs)"),
    ("/api/features", "features from one declaration each: their store, actions and permissions, with no code (api/features.rs)"),
    ("/api/streams", "streams: fast data that never ends, each with a time and a size limit, by grant (api/streams.rs)"),
    ("/api/definitions", "workers others use by name: versions, who agreed to what, what was learned, and one bounded run; off unless AMUX_WORKER_DEFINITIONS=1 (api/definitions.rs)"),
    ("/api/app-cicd", "an App's git repository, the workers allowed to release it, and its releases (api/app_cicd.rs)"),
    ("/api/skills", "skills list + save/delete"),
    ("/api/peek", "peek rendering steps (PEEK_SERVER_STEPS)"),
    ("/api/slash-commands", "slash commands"),
    ("/api/map", "map + geocoding"),
    ("/api/inference", "models: a registry of models (add, where each may run, install) and one run call across Ollama on this server, OpenAI-compatible endpoints and on-device runners (api/models.rs)"),
    ("/api/screens", "see and use a computer from the Screens tab: the computers that can be opened, and the live sockets (owner only; api/screens.rs, docs/design/screens.md)"),
    ("/api/bluetooth", "live relay for any Bluetooth LE device: raw GATT values in, out as lines in ~/.amux/bluetooth/live.jsonl (follow with tail -F; GET /api/bluetooth/file) and as SSE at /api/bluetooth/live (api/bluetooth.rs)"),
    ("/api/signatures", "documents sent to be signed: drafts, fields, sending, reminders, templates, the audit record (api/signatures/; the signer's side is /pub/sign)"),
    ("/api/bookings", "pages where people book time: event types, hours, meetings, one-time links, polls (api/bookings/; the guest's side is /pub/book)"),
    ("/api/analytics", "website and app analytics: projects, questions, people, dashboards, feature flags (api/analytics/; events arrive at /pub/t)"),
    ("/api/tools", "the Craft apps: install state and their files"),
    ("/api/healthkit", "Apple Health samples from the iPhone app"),
    ("/api/share", "token-addressed reads with no session: a device's push notification (push/mod.rs) and read-only shared map lists (api/map.rs)"),
    ("/api/graph", "Map tab graph mode: mind-map store + Obsidian vault import + fleet org-chart projection (api/graph.rs, AMUX-2886)"),
    ("/api/terminal", "Workspace tab web-terminal panes: local-shell PTY, base64 I/O, long-poll output (api/terminal.rs, AMUX-2885)"),
    ("/api/tailnet", "add this server to the owner's own tailnet: status, join (login link or auth key), leave (api/tailnet_join.rs)"),
    ("/api/reports", "Metrics tab report cards: CRUD + type registry + ops-server refresh fetchers (api/reports.rs, AMUX-2884)"),
    ("/api/env", "Declarative environment config: one YAML/JSON -> primitives (groups, workers; phase-2 schedules/columns/gates/files/global). Idempotent apply + dry-run + schema (api/env_config.rs, AMUX-2977)"),
    ("/api/history", "command history"),
    ("/api/task-history", "Tasks tab: every worker's task rows from the session snapshots (api/sessions_legacy.rs task_list)"),
    ("/api/file-openers", "which app or viewer opens a file, by platform and what is installed (api/file_openers.rs)"),
    ("/api/logs", "SPA Logs tab: python-shape events + raw over the structured request log (_amux_request_log) and the server-rs.log tracing tail (api/request_log.rs, AMUX-2605)"),
    ("/api/settings", "settings"),
    ("/api/push", "web push"),
    ("/api/dictation", "dictation history/dict CRUD + engine config (native whisper/gemini, api/dictation.rs)"),
    ("/api/dictate", "transcription — native whisper worker + gemini fallback (api/dictation.rs)"),
    ("/api/tts", "text-to-speech (read-aloud) synth + voices — native, api/tts.rs"),
    ("/api/torrents", "torrents"),
    ("/api/org", "org chart"),
    ("/api/gmail", "gmail oauth"),
    ("/api/debug", "debug endpoints, incl. this boundary registry"),
];

/// GET /api/debug/boundary — the registry as JSON, so which server owns which
/// family is a runtime fact, not archaeology (ethos rule 4).
///
/// `proxy_machinery` is stated explicitly because `proxied: []` alone is a
/// weak signal — CLAUDE.md already warns that an empty list "cannot report
/// incompleteness". Naming the absent forwarder tells a debugging session the
/// emptiness is STRUCTURAL (there is nothing left that could forward) rather
/// than a table that merely happens to be clear today.
pub async fn boundary() -> axum::Json<serde_json::Value> {
    // AF-320. `proxied: []` is the whole claim this endpoint makes, and an empty
    // list is exactly what a broken read would also produce. The population is
    // both family tables, so a zero here is readable as structural rather than
    // as unmeasured.
    axum::Json(crate::api::measured::measured(
        json!({
        "proxied": PROXIED_FAMILIES.iter().map(|f| json!({
            "family": f.family,
            "owner": "python",
            "why": f.why,
            "exit": f.exit,
        })).collect::<Vec<_>>(),
        "native": NATIVE_FAMILIES.iter().map(|(fam, note)| json!({
            "family": fam, "owner": "rust", "note": note,
        })).collect::<Vec<_>>(),
        "proxy_machinery": "removed (AMUX-2906) — the python server was deleted at 792ce1f and \
                            the forwarder's default target had become this same process on the \
                            retired legacy bind, i.e. a self-proxy loop. `proxied` is empty \
                            STRUCTURALLY, not incidentally.",
        "doc": "docs/rust-migration/server-boundary.md",
        }),
        PROXIED_FAMILIES.len() + NATIVE_FAMILIES.len(),
    ))
}
