//! axum router assembly (RR-0021, Invariant 13).
//!
//! Route groups land phase by phase. Every route added here must also appear
//! in the OpenAPI spec (RR checklist) and — for legacy-compat paths — in the
//! alias registry (RR-0018a).

pub mod account_switch;
pub mod agent_limit_resume;
pub mod alerts;
pub mod aliases;
pub mod auth;
pub mod avatars;
pub mod clipboard;
pub mod whereabouts;
pub mod board;
pub mod boundaries;
pub mod bridge;
pub mod contract;
pub mod deep_links;
pub mod desktop_handoff;
pub mod discover;
pub mod scratchpad;
pub(crate) mod send_profile;
pub(crate) mod board_groom;
pub mod prompt_block;
pub mod land_approvals;
pub mod calls;
pub mod calls_bridge;
pub mod calls_live;
pub mod land_queue;
pub mod land_red;
pub mod worker_control;
pub mod worker_identity;
pub mod app_cicd;
pub mod app_identity;
pub mod app_land;
pub mod app_packages;
pub mod app_release;
pub mod app_run;
pub mod app_sandbox;
pub mod capabilities;
pub mod cli_sandbox;
pub mod turn_checkpoints;
pub mod iterm2;
pub mod outside_sessions;
pub mod customer_isolation;
pub mod at_rest;
pub mod approval_cards;
pub mod decision_record;
pub mod replay_store;
pub mod turn_capture;
pub mod outbound;
pub mod outbound_files;
pub mod outbound_form;
pub mod outbound_pace;
pub mod dictation_clean;
pub mod dictation_events;
pub mod outbound_feed;
pub mod whatsapp;
pub mod schedule_authority;
pub mod schedule_trigger;
pub mod connector_scope;
pub mod email_scope;
pub mod email_welcome;
pub mod human_proof;
// Apple Health data (docs/design/health-data.md).
pub mod healthkit;
pub mod host_series;
pub mod loopback_trust;
pub mod contract_fresh;
pub mod prod_change;
pub mod runner;
pub mod doc_api;
pub mod doc_edits;
pub mod doc_merge;
pub mod done_line;
pub mod board_intake;
pub mod board_lifecycle;
pub mod board_themes;
pub mod branding;
pub mod brex;
pub mod browser;
pub mod browser_import;
pub mod browser_watch;
pub mod attribution;
pub mod audit;
pub mod browser_routing;
pub mod cdp_proxy;
pub mod browser_scope;
pub mod browser_live;
pub mod browser_batch;
pub mod browser_next;
pub mod browser_tabs;
pub mod browser_takeover;
pub mod browser_trace;
pub mod calendar;
pub mod calendar_upcoming;
pub mod chat_stream;
pub mod chat_delegate;
pub mod chat_context;
pub mod chat_worker;
pub mod chat_threads;
pub mod sidecar_scope;
pub mod sealed_routes;
pub mod sidecars;
pub mod commit_mentions;
pub mod compact_scan;
pub mod computer;
pub mod computer_mac;
pub mod config_iac;
pub mod move_bundle;
pub mod connection;
pub mod gcal;
pub mod connectors;
pub mod pending_question;
pub mod criteria;
pub mod crm;
pub mod crm_accounts;
pub mod crm_agent;
pub mod crm_feeds;
pub mod crm_approvals;
pub mod crm_campaigns;
pub mod crm_seq_approval;
pub mod crm_address;
pub mod crm_model;
pub mod crm_seq_rules;
pub mod crm_hub;
pub mod crm_mailboxes;
pub mod crm_email;
pub mod crm_close;
pub mod crm_outbound;
pub mod crm_voice;
pub mod crm_rb2b;
pub mod crm_instantly;
pub mod crm_signups;
pub mod deleted_substrate;
pub mod dependency_audit;
pub mod dictation;
pub mod edit_feedback;
pub mod email;
pub mod email_approval;
pub mod email_links;
pub mod email_prior;
pub mod email_intel;
pub mod env_config;
pub(crate) mod env_view;
pub mod file_pins;
pub mod file_openers;
pub mod file_viewer;
pub mod media_hls;
pub mod files;
pub mod file_visits;
pub mod fs;
pub mod git_guard;
pub mod gmail;
pub mod gmail_auth;
pub mod google_sa;
pub mod grants;
pub mod vault;
pub mod versions;
pub mod record_versions;
pub mod vault_secrets;
pub mod vault_spend;
pub mod chatgpt_app;
pub mod graph;
pub mod groups;
pub mod habits;
pub mod harness;
pub mod health;
pub mod idle_workers;
pub mod history;
pub mod history_ask;
pub mod history_ask_rank;
pub mod history_backfill;
pub mod interactions;
pub mod ledger;
pub mod ledger_checkpoint;
pub mod ledger_graph;
pub mod ledger_outcomes;
pub mod ledger_package;
pub mod ledger_view;
pub mod ledger_words;
pub mod trace;
pub mod request_status;
pub mod instruction_provenance;
pub mod mcp_lineage;
pub mod agent_commit;
pub mod cli_telemetry;
pub mod invariants_api;
pub mod journal;
pub mod launch_context;
pub mod layout_presets;
pub mod social;
pub mod social_browser;
pub mod social_threads;
pub mod social_tiktok;
pub mod social_account;
pub mod social_api;
pub mod social_verbs;
pub mod social_devto;
pub mod social_native;
pub mod social_publish;
pub mod social_slots;
pub mod governance;
// Governance PR 21: access review and incident timeline for the compliance skill.
pub mod compliance;
pub mod mfa;
pub mod scim;
pub mod security_posture;
pub mod sso;
pub mod log_search;
pub mod lookup;
pub mod location;
pub mod bluetooth;
pub mod screens;
pub mod map;
pub mod model_helper;
mod map_geo;
pub mod models;
pub mod map_store;
pub mod mcp;
mod mcp_inherit;
pub mod legacy_routes;
pub mod measured;
pub mod decision_digest;
pub mod directive;
pub mod needs_input;
pub mod needs_input_auto;
pub mod notetaker;
pub mod memories;
pub mod accountability;
pub(crate) mod hook_python;
pub(crate) mod native_status;
pub(crate) mod claude_config;
pub(crate) mod cross_site;
pub mod message_codes;
pub mod metrics;
pub mod traces;
pub mod observability;
pub mod offline_origin;
pub mod ops;
pub mod orchestrate;
pub mod orchestrations;
pub(crate) mod opportunities;
pub mod org;
mod org_sessions;
pub mod model_relay;
pub mod sealed_calls;
pub mod sealed_live;
pub mod sealed_net;
pub mod org_people;
pub(crate) mod pane_prompts;
pub mod pages;
mod page_admin;
pub(crate) mod people;
pub mod page_gateway;
mod page_studio;
pub mod page_api;
mod page_files;
mod page_parts;
pub mod photos;
mod photos_import;
mod photos_places;
mod photos_query;
pub mod palette;
pub mod palette_history;
pub mod pinned;
pub mod planning;
pub mod policy;
pub mod boxes;
pub mod pipeline_runs;
pub mod pipelines;
pub(crate) mod pipelines_data;
pub(crate) mod pipelines_bottleneck;
pub(crate) mod pipelines_changes;
pub(crate) mod pipelines_priority;
pub(crate) mod pipelines_releases;
pub(crate) mod pipelines_search;
pub(crate) mod pipelines_snapshot;
pub(crate) mod pipelines_spend;
pub(crate) mod pipelines_trail;
pub(crate) mod pipelines_usage;
pub mod box_ui;
pub mod prefs;
pub mod py_proxy;
pub mod recipient_history;
pub mod reclaim;
pub(crate) mod reclaim_owner;
pub mod tiering;
pub mod reconciliation;
pub mod recording_ask;
pub mod recording_blocks;
pub mod recording_insights;
pub mod recording_live;
pub mod recording_sessions;
pub mod recording_sound;
pub mod recording_stream;
pub mod recordings;
pub(crate) mod stt;
pub(crate) mod transcription;
pub mod reports;
pub mod request_log;
pub mod route_metrics;
pub mod review;
pub mod reviews;
mod reviews_git;
pub mod reviews_import;
pub mod saved_messages;
pub mod schedules;
pub mod scope;
pub mod mac_permissions;
pub mod screen;
pub mod search;
pub mod self_update;
pub(crate) mod repeat_ask;
pub(crate) mod request_keeper;
pub(crate) mod send_probe;
pub mod session_verbs;
#[cfg(test)]
mod shell_owner_proof_independent;
pub mod sessions_git;
pub mod worker_worktrees;
pub mod worktrees;
pub(crate) mod owner_sessions;
pub(crate) mod owner_direction;
mod peer_update;
pub mod sessions_legacy;
mod transcript_seek;
pub mod worker_files;
pub mod artifact_address;
pub mod artifacts;
pub mod worker_projection;
pub mod settings;
pub mod analytics;
pub mod network;
pub mod bookings;
pub mod simple;
pub mod skill_examples;
pub mod skills;
pub mod signals;
pub mod signatures;
pub mod event_subs;
pub mod worker_deleted;
pub mod standing_approvals;
pub mod skin;
pub mod speedtest;
pub mod sql;
pub mod live;
pub mod sse;
pub mod typing;
pub mod rt;
mod rt_screen;
pub mod rt_y;
pub mod conversations;
/// The one writer of `steering_queue` rows (primitive integrity audit 2026-11-26).
pub(crate) mod steering_store;
pub(crate) mod conversation_carry;
pub mod converse;
mod converse_live;
mod converse_models;
pub mod converse_session;
mod converse_log;
mod converse_sideband;
mod converse_sidecar;
pub mod converse_tools;
mod asset_slim;
pub mod static_files;
pub mod stats;
pub mod velocity;
pub mod sync;
pub mod telegram;
pub mod tailnet_join;
pub mod terminal;
// Outside apps: installed list and each app's browser build (docs/design/external-tools.md).
pub mod tools;
pub mod torrents;
pub mod tts;
pub mod tunnel;
pub(crate) mod goal_loop;
pub(crate) mod promise_nudge;
pub(crate) mod restart_resume;
pub(crate) mod turn_end;
pub mod upload;
pub mod usage;
pub mod usage_accounts;
pub(crate) mod usage_profiles;
pub mod verify;
pub mod why;
pub mod worker_create;
pub mod worker_monitor;
pub(crate) mod worktree_profiles;
pub mod outcome_plan;
pub mod workspace_plan;
pub mod intent;
pub mod intent_store;
pub mod work;
pub(crate) mod work_turn;
pub mod intent_items;
pub mod intent_record;
pub mod worker_exec;
pub(crate) mod lifecycle_turns;
pub mod workers;
mod worker_messaging;
mod mention_grants;
pub mod workers_deadletters;

use crate::db::SharedStore;
use axum::Router;
use std::{sync::Arc, time::Instant};
use tower_http::compression::{predicate::{DefaultPredicate, Predicate}, CompressionLayer};

/// Shared application state for handlers.
#[derive(Clone)]
pub struct AppState {
    pub store: SharedStore,
    pub started: Instant,
    /// Content hash of the running binary, the `build` discriminator that
    /// the Python CLAUDE.md workflow leans on: "did the server actually
    /// change under me?" must be answerable from /health.
    pub build_hash: String,
    /// Bearer token; None disables auth (tests, first-run).
    pub auth_token: Option<String>,
    /// `false` until startup reconciliation completes. The listener binds
    /// BEFORE reconciliation so the fleet gets 503s instead of connection-
    /// refused during the startup window (AMUX-3969b: 88s blackout).
    pub reconciled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The apps origin's router: `/app/<id>/` and nothing else
/// (static_files/apps_origin.rs). Served on its own listener.
pub fn apps_router() -> Router {
    static_files::apps_origin::router()
}

/// The Craft origin's router: the Craft apps' browser builds and nothing else
/// (tools.rs). Served on its own listener.
pub fn craft_router() -> Router {
    tools::origin_routes()
}

pub fn router(state: AppState) -> Router {
    router_with_connector_transport(state, Arc::new(crate::integrations::email::ReqwestTransport::new()))
}

/// Supply the connector network boundary while retaining production authentication,
/// routing and storage. Private provider rigs use this; production uses reqwest.
pub fn router_with_connector_transport(
    state: AppState,
    http: Arc<dyn crate::integrations::email::HttpTransport>,
) -> Router {
    let connector_ctx = Arc::new(connectors::ConnectorsCtx {
        http: http.clone(), home: crate::config::amux_home(),
    });
    let gmail_ctx = Arc::new(gmail_auth::GmailAuthCtx::new(http.clone(), crate::config::amux_home()));
    // For the request-log layer below — `state` itself is consumed by
    // `.with_state` before the outermost wrap.
    let store_for_reqlog = state.store.clone();
    capabilities::install_store(state.store.clone());
    doc_edits::install_store(state.store.clone());
    approval_cards::install_store(state.store.clone());
    crm_email::install_store(state.store.clone());
    schedule_authority::install_store(state.store.clone());
    page_api::install_state(state.clone());
    let state_for_member_identity = state.clone();
    let state_for_sidecars = state.clone();
    let state_for_cross_site = state.clone();
    let protected = Router::new()
        .route("/api/sync", axum::routing::get(sync::delta_sync))
        .route("/api/events", axum::routing::get(sse::events))
        .nest("/api/board", board::routes())
        .nest("/api/board-groom", board_groom::routes())
        // Dead-letter routes merge into the workers nest (RR-0068): same
        // /api/workers prefix, second nest at one path is an axum conflict.
        .nest(
            "/api/workers",
            workers::routes().merge(workers_deadletters::routes()),
        )
        .route(
            "/api/ollama/models",
            axum::routing::get(workers::ollama_models),
        )
        .route("/api/models", axum::routing::get(workers::model_catalog))
        .route("/api/peek/steps", axum::routing::get(session_verbs::peek_steps))
        .route("/api/session-renames", axum::routing::get(session_verbs::session_renames))
        .route("/api/sessions/{name}/task-history", axum::routing::get(sessions_legacy::task_history))
        .route("/api/sessions/{name}/quota", axum::routing::get(agent_limit_resume::worker_quota))
        .route("/api/sessions/{name}/files-written", axum::routing::get(worker_files::files_written))
        .route("/api/sessions/{name}/artifacts", axum::routing::get(artifacts::worker_artifacts))
        .route("/api/sessions/{name}/monitoring", axum::routing::get(worker_monitor::monitoring))
        .route("/api/sessions/{name}/monitoring/moment", axum::routing::get(worker_monitor::moment))
        .route("/api/artifacts", axum::routing::get(artifacts::all_artifacts))
        .route("/api/artifacts/resolve", axum::routing::get(artifact_address::resolve))
        .route("/api/task-history", axum::routing::get(sessions_legacy::task_list))
        .route("/api/task-history/at", axum::routing::get(sessions_legacy::task_at_batch))
        .route("/api/task-history/links", axum::routing::get(sessions_legacy::task_links))
        .route("/api/task-history/requests", axum::routing::get(sessions_legacy::owner_requests))
        .route("/api/scratchpad/config", axum::routing::get(scratchpad::get_config).put(scratchpad::put_config))
        .nest("/api/memories", memories::routes())
        .nest("/api/traces", traces::routes())
        .merge(accountability::routes())
        .nest("/api/schedules", schedules::routes())
        // AMUX-5237: named clearance signals. A card waits with
        // blocked_on="signal:<name>"; POST /api/signals/<name> raises it,
        // clears those waits and wakes their lanes.
        .nest("/api/signals", signals::routes())
        .nest("/api/subscriptions", signals::subscription_routes())
        // RR-0110: universal FTS5 search across cards (incl. their log lines),
        // messages, memories, workers, journal and schedules. Net-new — there
        // was never a /api/search in the Python server or the SPA.
        .nest("/api/search", search::routes())
        // RR-0109: `why` — the provenance explainer over the durable trails
        // (state-event journal, request log, card log, schedule runs/audit,
        // turn ledger). The CLI verb is a printer over this; the correlation
        // lives here so there is one place to be wrong.
        .nest("/api/why", why::routes())
        // One worker's browser, tool and API actions, newest first (audit.rs).
        .nest("/api/audit", audit::routes())
        .nest("/api/verify", verify::routes())
        .nest(
            "/api/harness",
            harness::routes()
                .merge(planning::routes())
                .merge(reconciliation::routes()),
        )
        .nest("/api/policy", policy::routes())
        .nest("/api/boxes", boxes::routes())
        .merge(pipelines::routes())
        .nest("/api/prefs", prefs::routes())
        .nest("/api/clipboard", clipboard::routes())
        .nest("/api/brex", brex::routes())
        .nest("/api/criteria", criteria::routes())
        .nest("/api/metrics", metrics::routes())
        .nest("/api/reclaim", reclaim::routes())
        .nest("/api/tiering", tiering::routes())
        .nest("/api/usage", usage::routes())
        .nest("/api/velocity", velocity::routes())
        .nest("/api/review", review::routes())
        .merge(reviews::routes())
        .nest("/api/alert", alerts::routes())
        .route("/api/stats/daily", axum::routing::get(stats::daily))
        // The writer for the baseline `daily` already reads (AMUX-2871).
        .route("/api/stats/reset", axum::routing::post(stats::reset))
        .route(
            "/api/branding",
            axum::routing::get(branding::get_branding)
                .post(branding::post_branding)
                .delete(branding::delete_branding),
        )
        // base64 icons: the handler's own 5MB check must answer (Python's
        // 400), not axum's 2MB default 413.
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
        .route(
            "/api/branding/asset/{fname}",
            axum::routing::get(branding::serve_asset),
        )
        .nest("/api/email", email::routes_for(state.store.clone()))
        .nest("/api/cal-events", calendar::routes())
        .nest("/api/gcal", gcal::routes())
        // Legacy SHAPE (not just path): the SPA renders this array (RR-0075).
        // POST creates a FLEET worker (an env file), which is a different
        // substrate from POST /api/workers (a `workers` table row) — the
        // cutover moved GET and left the SPA's create dialog 405ing.
        .route(
            "/api/sessions",
            axum::routing::get(sessions_legacy::list_sessions_legacy)
                .post(sessions_legacy::create_session_legacy),
        )
        // Per-name session verbs — NATIVE (AMUX-2598): peek/send/config/
        // start/stop/resize/duplicate/clone/steer/share/… answer from the
        // fleet substrate (env files + tmux + shared DB), api/session_verbs.rs.
        // Was PROXIED_FAMILIES' SessionVerbs row; the rust-worker 501 pointer
        // guard moved into the module's dispatch.
        // The Photos tab's BYO Mixpeek connection (api/photos.rs).
        .merge(photos::routes())
        // Documents to sign: the sender at /api/signatures, the signer at /pub/sign.
        .merge(signatures::routes(signatures::Parts::live()))
        // Craft > Scheduling (guests at /pub/book) and the Analytics tab (events at /pub/t).
        .merge(bookings::routes())
        .merge(analytics::routes(crate::config::amux_home()))
        .merge(network::routes())
        .merge(palette::routes())
        .merge(palette_history::routes())
        .merge(session_verbs::routes())
        .merge(typing::routes())
        .merge(boundaries::routes())
        // Realtime rooms (api/rt.rs): one WebSocket per tab multiplexing
        // ephemeral per-resource rooms, with an SSE + POST fallback.
        .merge(rt::routes())
        // Work that outlives its request: progress, retry, cancel (api/ops.rs).
        .merge(ops::routes())
        .merge(conversations::routes())
        // Identity is config-introspection over server.env + ~/.claude.json
        // this server already reads — NATIVE, not a fleet capability
        // (AMUX-2597 addendum: the SPA's _initIdentity boot call 404'd here).
        .route("/api/identity", axum::routing::get(identity))
        // Uniform per-capability scope read/write — NATIVE (AMUX-2608: the
        // LAST python-proxied family; its cutover emptied PROXIED_FAMILIES).
        .nest("/api/scope", scope::routes())
        .nest("/api/orchestrate", orchestrate::routes())
        .nest("/api/board-lifecycle", board_lifecycle::routes())
        // Nothing proxies. py_proxy::PROXIED_FAMILIES is EMPTY post-AMUX-2608
        // and the forwarder it fed was deleted in AMUX-2906, so the merge that
        // used to sit here (already a no-op) is gone too — the registry, the
        // /api/debug/boundary view and tests/proxy_composition.rs remain the
        // standing proof of the cutover. Matrix:
        // docs/rust-migration/server-boundary.md.
        .nest("/api/browser", browser::routes())
        // Rung 3 of the access ladder (AMUX-5300): CUA computer-use sandboxes,
        // one Docker desktop per lane. api/computer.rs.
        .nest("/api/computer", computer::routes())
        // Which running workers are idle, and stopping the longest idle.
        .nest("/api/idle-workers", idle_workers::routes())
        // Server-machine screen capture (AMUX-4661): a real macOS Screen
        // Recording permission grant needs the OS's own native prompt, not a
        // manually-added System Settings entry — see screen.rs header for why.
        // Loopback-only; the fleet's remote/tunnel-facing paths don't reach it.
        .nest("/api/screen", screen::routes())
        // macOS permissions for Amux, measured, and asked for from Settings
        // (api/mac_permissions.rs, mac_app.rs).
        .nest("/api/mac-permissions", mac_permissions::routes())
        // File VIEWER family — NATIVE (AMUX-2598): payload + raw range
        // streaming + vtt + ffmpeg prepare/transcode with durable job state
        // (api/file_viewer.rs; was PROXIED_FAMILIES' /api/file namespace row).
        .nest("/api/file", file_viewer::routes())
        // File opener routing: which app or viewer to use (api/file_openers.rs).
        // Separate prefix because file_viewer has a /{*rest} catch-all.
        .nest("/api/file-openers", file_openers::routes())
        // Outside apps the installer put on this machine (api/tools.rs).
        .nest("/api/tools", tools::routes())
        // Ebook library index (calibre metadata.db / opf scan) — top-level
        // path in python, so top-level here.
        .route("/api/library", axum::routing::any(file_viewer::library))
        // Legacy Files spellings (primitive integrity audit P1): the listing,
        // download and raw-body upload are thin adapters onto /api/fs,
        // /api/file/raw and the chunked upload's writer (api/files.rs).
        .nest("/api/files", files::routes())
        // Who still calls a retired spelling, from the request log's raw paths
        // (api/legacy_routes.rs). Protected: it names caller sessions.
        .route(
            "/api/debug/legacy-routes",
            axum::routing::get(legacy_routes::debug),
        )
        // /api/fs/* is the SPA's Files contract (multipart upload + dir
        // field, open/mkdir/rename/read/list/search/delete on ABSOLUTE
        // paths), the one browse API. NATIVE port of the python handlers
        // (api/fs.rs), same wire shapes.
        .nest("/api/fs", fs::routes().layer(axum::middleware::from_fn(capabilities::fs_gate)))
        .nest("/api/versions", versions::routes().layer(axum::middleware::from_fn(capabilities::fs_gate)))
        // Edit a text file as a participant in its room (api/doc_api.rs).
        .nest("/api/doc", doc_api::routes().layer(axum::middleware::from_fn(capabilities::fs_gate)))
        .nest("/api/record-versions", record_versions::routes())
        .route("/api/workers/{name}/capabilities", axum::routing::get(capabilities::view))
        .route("/api/workers/{name}/sandbox", axum::routing::get(cli_sandbox::view))
        .route("/api/workers/{name}/checkpoints", axum::routing::get(turn_checkpoints::list_handler))
        .route("/api/workers/{name}/checkpoints/{n}/restore", axum::routing::post(turn_checkpoints::restore_handler))
        .route("/api/workers/{name}/isolation", axum::routing::get(customer_isolation::view))
        .route("/api/security/at-rest", axum::routing::get(at_rest::view))
        .route("/api/security/at-rest/decrypt", axum::routing::post(at_rest::decrypt))
        .route("/api/workers/{name}/history", axum::routing::get(instruction_provenance::view))
        // The SPA Files BROWSER's listing + dir autocomplete — native, same
        // module (top-level paths in python, so top-level here).
        .route("/api/ls", axum::routing::any(fs::ls))
        .route(
            "/api/autocomplete/dir",
            axum::routing::any(fs::autocomplete_dir),
        )
        // Chunked upload: /api/upload/start, /api/upload/:id/chunk/:n,
        // /api/upload/:id/finish — native Rust (no Python proxy).
        .nest("/api/upload", upload::routes())
        .nest("/api/uploads", upload::serve_routes())
        // Groups/tags (AMUX-2594/AMUX-2597): NATIVE — the list derives from
        // CC_TAGS env files, config from the shared group_config table
        // (api/groups.rs). Both spellings, matching python's alias.
        .nest("/api/groups", groups::routes())
        .nest("/api/tags", groups::tags_routes())
        .nest("/api/journal", journal::routes())
        // CRM: a PORT of the python contract, not a new feature — the schema and
        // 308 live contacts survived the cutover with no routes to reach them
        // (AMUX-2929).
        .nest("/api/crm", crm::routes().merge(crm_accounts::routes()).merge(crm_agent::routes()).merge(crm_outbound::routes()).merge(crm_voice::routes()).merge(crm_close::routes()).merge(crm_campaigns::routes()).merge(crm_mailboxes::routes()).merge(crm_rb2b::routes()).merge(crm_instantly::routes()).merge(crm_seq_approval::routes()).merge(crm_model::routes()).merge(crm_seq_rules::routes()).merge(crm_hub::routes()))
        .nest("/api/speedtest", speedtest::routes())
        .nest("/api/layout-presets", layout_presets::routes())
        // Social posting and results (AA-42): YouTube first, the rest report their gate.
        .nest("/api/social", social::routes())
        .nest("/api/pinned", pinned::routes())
        .nest("/api/file-pins", file_pins::routes())
        // The New Worker / Connect modals' supporting reads (AMUX-2871).
        .merge(worker_create::routes())
        .merge(outcome_plan::routes())
        .merge(workspace_plan::routes())
        .merge(intent::routes())
        .merge(intent_store::routes())
        .merge(work::routes())
        .merge(opportunities::routes())
        .merge(pipeline_runs::routes())
        .merge(intent_items::routes())
        .merge(worker_exec::routes())
        .merge(chat_threads::routes())
        .nest("/api/saved-messages", saved_messages::routes())
        .merge(habits::routes())
        .merge(observability::routes())
        // Writes that used to sit in the public debug routers below, where a LAN
        // or tailnet peer reached them with no credential: the nudges switch sets
        // CC_STANDING_ORDERS at any scope, and run ticks any system job.
        .route(
            "/api/board/nudges",
            axum::routing::get(crate::runtime_jobs::board_drive::get_nudges)
                .patch(crate::runtime_jobs::board_drive::patch_nudges),
        )
        .route(
            "/api/system-jobs/{id}/run",
            axum::routing::post(crate::runtime_jobs::registry::run_system_job),
        )
        .merge(connectors::routes_with(connector_ctx.clone()))
        .merge(social_api::routes())
        .nest("/api/telegram", telegram::routes_with(http))
        .merge(grants::routes())
        // AMUX-5270: the owner's standing answers to escalations.
        .merge(standing_approvals::routes())
        // AMUX-5286: the owner's one-at-a-time triage queue.
        .merge(needs_input::routes())
        .merge(needs_input_auto::routes())
        .merge(decision_digest::routes())
        .merge(directive::routes())
        .merge(contract::routes())
        .merge(land_approvals::routes())
        // Outbound phone calls (calls.rs, docs/design/phone-calls.md).
        .merge(calls::routes())
        .merge(approval_cards::routes())
        .merge(decision_record::routes())
        .merge(turn_capture::routes())
        .merge(outbound::routes())
        .merge(outbound_feed::routes())
        .merge(whatsapp::routes())
        .merge(schedule_authority::routes())
        .merge(mfa::routes())
        .merge(sso::routes())
        .merge(security_posture::routes())
        .merge(scim::routes())
        .merge(compliance::routes())
        .merge(bridge::routes())
        .merge(land_queue::routes())
        .merge(vault::routes())
        .merge(vault_secrets::routes())
        // People's pictures beside their names (avatars.rs).
        .merge(avatars::routes())
        // What each person has open right now, behind every avatar (whereabouts.rs).
        .merge(whereabouts::routes())
        .merge(chatgpt_app::routes())
        .merge(chat_delegate::routes())
        .merge(self_update::routes())
        // AMUX-2888: the client controls the SPA and CLI already call. Status
        // answers 200 with ported:false; start/stop answer an honest 501.
        .nest("/api/tunnel", tunnel::routes())
        // Skills / slash-commands / map: the SPA tabs' data (AMUX-2586 #6).
        .nest("/api/skills", skills::routes())
        .nest("/api/mcp", mcp::routes())
        .merge(discover::routes())
        .nest("/api/sql", sql::routes())
        .nest("/api/pages", pages::api_routes())
        .nest("/api/page-api", page_api::routes())
        .nest("/api/app-cicd", app_cicd::routes())
        .merge(page_studio::kit_routes())
        .nest("/api/slash-commands", skills::slash_routes())
        .nest("/api/map", map::routes())
        // Models: one inference API for Ollama on this server and on-device runners (models.rs).
        .nest("/api/inference", models::routes())
        // Bluetooth: any BLE device's raw values, to one bounded file and live subscribers (bluetooth.rs).
        .nest("/api/bluetooth", bluetooth::routes())
        // Screens: see and use a computer; owner only (screens.rs).
        .nest("/api/screens", screens::routes())
        // Apple Health data from the iPhone app (api/healthkit.rs): owner-only writes, readable by workers.
        .nest("/api/healthkit", healthkit::routes())
        // A device's push notification, fetched once by its token
        // (push/mod.rs: the push payload itself carries no content).
        .route("/api/share/push/{token}", axum::routing::get(crate::push::shared_notification))
        // Read-only shared map lists (/s/map/{token}, /api/share/map/{token}).
        .merge(map::public_routes())
        // Map tab's graph mode: mind-map store + Obsidian import + the fleet
        // org-chart projection (AMUX-2886 — tables existed, routes did not).
        .nest("/api/graph", graph::routes())
        // Workspace tab web-terminal panes: local-shell PTY over base64 I/O +
        // long-poll output (AMUX-2885 — every keystroke 404'd since cutover).
        .nest("/api/terminal", terminal::routes())
        .nest("/api/tailnet", tailnet_join::routes())
        // Metrics tab report cards: CRUD + registry + ops-server refresh
        // (AMUX-2884 — the table kept its rows, the routes never mounted).
        .nest("/api/reports", reports::routes())
        // Declarative environment config: one YAML -> the primitives
        // (groups, workers; phase 2: schedules/columns/gates/files) — AMUX-2977.
        .nest("/api/env", env_config::routes())
        // A sign-in code texted to the owner, for the worker signing in.
        .nest("/api/message-codes", message_codes::routes())
        .nest("/api/history", history::routes())
        // Logs tab (AMUX-2605): python-shape /api/logs + /api/logs/raw over
        // the structured request log + tracing tail (api/request_log.rs).
        .nest("/api/logs", request_log::routes())
        .merge(interactions::routes())
        .merge(ledger::routes())
        .merge(trace::routes())
        .merge(request_status::routes())
        .merge(cli_telemetry::routes())
        .nest("/api/settings", settings::routes())
        .nest("/api/push", crate::push::routes())
        // Record tab (AMUX-4624): device recordings synced into a folder and
        // transcribed locally. The folder is the store; see the module docs.
        .nest("/api/recordings", recordings::routes())
        // Converse tab: the log of hands-free voice conversations with a
        // worker, replay and expiry. The folder is the store (api/converse.rs).
        .merge(converse::routes())
        .nest("/api/dictation", dictation::routes())
        .merge(transcription::routes())
        .merge(stt::routes())
        // Transcription lives at the TOP-LEVEL /api/dictate (python parity);
        // the dictation module owns it and answers NATIVELY (AMUX-2598:
        // whisper worker + gemini fallback in this process). Body limit off:
        // audio runs to 25MB raw / ~33MB base64, and the handler's own 413
        // must answer, not axum's 2MB default.
        .route(
            "/api/dictate",
            axum::routing::post(dictation::dictate)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        // Text-to-speech (read-aloud): top-level EXACT paths the SPA calls
        // (POST /api/tts, GET /api/tts/voices) — mounted flat rather than
        // nested so `POST /api/tts` matches with no trailing-slash ambiguity.
        // Default body limit is fine: the body is text, not audio.
        .route("/api/tts", axum::routing::post(tts::synth))
        .route("/api/tts/voices", axum::routing::get(tts::voices))
        .nest("/api/torrents", torrents::routes())
        .nest("/api/org", org::routes())
        // Absolute-path routes (merged, not nested): the gmail callback
        // below is public, and a nest wildcard at /api/gmail would shadow it.
        .merge(gmail_auth::routes_with(gmail_ctx.clone()))
        // The mailbox half — labels/inbox/thread/send over GmailClient
        // (AMUX-2883: the Mail view's calls 404'd since the python retirement).
        .merge(gmail::routes())
        // AMUX-2599 — three endpoints the SPA calls on EVERY load that 404'd
        // here. Each 404 body deserialized cleanly into the client's success
        // path, so all three failed silently: no branch badges, per-worker
        // gates rendering as deleted, and an unactionable red offline banner.
        .route(
            "/api/sessions-git",
            axum::routing::get(sessions_git::sessions_git),
        )
        .route(
            "/api/worker-worktrees",
            axum::routing::get(worker_worktrees::worker_worktrees),
        )
        .route("/api/worktrees", axum::routing::get(worktrees::worktrees))
        .route(
            "/api/board/themes",
            axum::routing::get(board_themes::board_themes),
        )
        .route("/api/lookup", axum::routing::post(lookup::lookup))
        .route(
            "/api/lookup/bulk",
            axum::routing::post(lookup::bulk_read)
                // JSON may escape one source byte as six (`\u0000`); the
                // handler still enforces 512 KiB of decoded file content.
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/api/skin", axum::routing::get(skin::get_skin))
        .route("/api/config/export", axum::routing::get(config_iac::export))
        .route("/api/config/apply", axum::routing::put(config_iac::apply))
        // The move bundle (cloud-self-service.md 7.1): config plus allowlisted
        // data, one document. A real board with years of card history exported
        // at 239 MB and the old 100 MB ceiling answered 413 (amux Cloud e2e,
        // 2026-10-18; customer hosts are not behind Cloudflare's proxy, so its
        // cap never applied). `amux import` sends it gzipped (about 4x
        // smaller), and the handler caps the decompressed JSON too.
        .route("/api/move/export", axum::routing::get(move_bundle::export))
        .route(
            "/api/move/import",
            axum::routing::post(move_bundle::import)
                .layer(axum::extract::DefaultBodyLimit::max(move_bundle::MAX_IMPORT_BYTES)),
        )
        .route(
            "/api/board/commit-mentions",
            axum::routing::get(commit_mentions::commit_mentions),
        )
        // AMUX-3608's sibling of the line above: same data source (git joined to
        // card ids), same discipline (surfaces candidates, closes nothing). It
        // asks the opposite question — commit-mentions finds OPEN cards a commit
        // already fixed; this finds CLOSED cards whose files no longer exist.
        .route(
            "/api/board/deleted-substrate",
            axum::routing::get(deleted_substrate::deleted_substrate),
        )
        // The shared-checkout staged-guard's endpoint. UNROUTED since the
        // rust cutover — 405, ~1,147 calls/hour, and the installed
        // .git/hooks/amux-staged-guard swallowed every one of them
        // (`except Exception: return 0`), so every commit on every shared
        // checkout has been unguarded and SILENT about it. See api/git_guard.rs.
        // AF-133: scope a body limit to THIS route. `paths` is the staged file
        // list, so the payload scales with the size of the commit, and axum's
        // 2MB default answered a big staged set with a transport-layer 413 —
        // 17 of them in ten minutes on 2026-08-22. The hook can only read a 413
        // as an error and fail open, so cross-session sweep protection was
        // absent on exactly the LARGEST commits, which are the ones most likely
        // to sweep a peer's work. Same defect and same fix already reasoned for
        // branding above: "the handler's own check must answer, not axum's 2MB
        // default 413". Scoped on the MethodRouter rather than the Router so it
        // covers this route only and does not silently widen its neighbours.
        .route(
            "/api/git/staged-guard",
            axum::routing::post(git_guard::staged_guard)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        // AF-123: OBSERVED edit records from the Bash hook pair — mtimes that
        // moved during a command, reported rather than parsed, so a heredoc
        // or an extensionless path cannot hide a write from attribution.
        .route(
            "/api/git/observed-edits",
            axum::routing::post(git_guard::observed_edits),
        )
        // AF-127: the per-verdict OUTCOME instrument. The guard records its
        // verdict as a row; the hook reports what resolved a block (declared
        // override / observed trim); the debug read computes the mix.
        .route(
            "/api/git/guard-outcome",
            axum::routing::post(git_guard::guard_outcome),
        )
        .route(
            "/api/debug/guard-outcomes",
            axum::routing::get(git_guard::guard_outcomes_debug),
        )
        // Client diagnostic beacons (AR-128): the SPA sends geometry/tap
        // traces for mobile layout debugging.
        //
        // This used to log ONLY `kind`, at debug!, and throw the body away.
        // Measured 2026-08-13: 299 beacons received — 47 peek-geo, 51 boot-geo,
        // 31 peek-geo-kbd, 2 card-menu-geo — every one of them from a real
        // phone, every payload discarded. The numbers these beacons exist to
        // carry (the rect the menu ACTUALLY landed at, visualViewport offset,
        // innerHeight) never survived the receiver, so the one instrument built
        // to answer "why does this render off-screen on the owner's iPhone but not
        // in any simulator" could not answer it. A beacon whose payload is
        // dropped is the same as no beacon, and it costs more, because it
        // reads as covered (ethos rule 4).
        //
        // Now: full payload at INFO (greppable in server-rs.log) AND a bounded
        // ring readable over HTTP, because "ask the server, do not grep for it"
        // is this repo's own rule and a grep cannot be pointed at a phone.
        .route(
            "/api/client-debug",
            axum::routing::post(client_debug_post).get(client_debug_get),
        )
        .route("/api/log-search", axum::routing::get(log_search::search))
        .route(
            "/api/memory/global",
            axum::routing::get(global_memory_get).post(global_memory_post),
        )
        .route(
            "/api/offline-origin",
            axum::routing::get(offline_origin::offline_origin),
        )
        // Public links to an app's port (static_files/public_links.rs). The
        // list and its changes are the owner's; only /pub/<id>/ is public.
        .route(
            "/api/page-links",
            axum::routing::get(static_files::public_links::list).post(static_files::public_links::create),
        )
        .route(
            "/api/page-links/{id}",
            axum::routing::delete(static_files::public_links::revoke).patch(static_files::public_links::rename),
        )
        .route(
            "/api/page-links/{id}/approve",
            axum::routing::post(static_files::public_links::approve),
        )
        // Every domain here, and the ones that are not an app's (static_files/shared_domains.rs).
        .route(
            "/api/domains",
            axum::routing::get(static_files::shared_domains::list).post(static_files::shared_domains::add),
        )
        .route(
            "/api/domains/connection",
            axum::routing::get(static_files::domains_connection::read).post(static_files::domains_connection::save),
        )
        .route(
            "/api/domains/{host}",
            axum::routing::post(static_files::shared_domains::check).delete(static_files::shared_domains::remove),
        )
        // An app's own hostnames (static_files/domains.rs).
        .route(
            "/api/page-links/{id}/domains",
            axum::routing::get(static_files::domains::list).post(static_files::domains::add),
        )
        .route(
            "/api/page-links/{id}/domains/{host}",
            axum::routing::post(static_files::domains::change).delete(static_files::domains::remove),
        )
        // A published app's own amux access and credential (app_identity.rs).
        .route(
            "/api/page-links/{id}/api",
            axum::routing::post(static_files::public_links::set_api),
        )
        .route(
            "/api/page-links/{id}/app-token",
            axum::routing::post(static_files::public_links::new_app_token),
        )
        // A one-time link that opens an app inside amux on the apps origin.
        .route(
            "/api/page-links/{id}/open",
            axum::routing::post(static_files::apps_origin::open),
        )
        // An HTML file from the Files tab, opened as its folder's website on
        // the apps origin.
        .route(
            "/api/page-links/site-view",
            axum::routing::post(static_files::apps_origin::site_view),
        )
        // The address copied links are built on (deep_links.rs).
        .merge(deep_links::routes())
        // A retry of an already-applied command gets its receipt instead of a
        // second run (interactions.rs). Innermost, so every gate below admits it first.
        .layer(axum::middleware::from_fn(interactions::replay_prior))
        // Who may act on a worker, and which names may address one.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            worker_control::guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            policy::enforce,
        ))
        // The owner's kill switch (governance.rs): while engaged, no worker,
        // app or policy publishes, sends email or mints a connector token.
        .layer(axum::middleware::from_fn(governance::kill_gate))
        // Contract rule 10 (AH-387): a claimed worker identity carries that
        // worker's minted token. Inside require_bearer, so it sees only
        // admitted requests.
        // What a worker inside a customer boundary may ask for at all (sealed_routes.rs).
        // Inside the identity check, so the name it goes by is proven.
        .layer(axum::middleware::from_fn_with_state(state.clone(), sealed_routes::gate))
        .layer(axum::middleware::from_fn(worker_identity::enforce))
        // The ledger's actor (ledger.rs): resolved just inside auth, so the
        // owner proof it stamps is visible, and carried out to the interaction
        // receipt on the response.
        .layer(axum::middleware::from_fn(ledger::stamp))
        // Which MCP client drove this call (mcp_lineage.rs): accepts the MCP
        // server's own `x-amux-via` hop header and strips any forged one, just
        // inside auth and outside the ledger stamp, which records it.
        .layer(axum::middleware::from_fn(mcp_lineage::layer))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ));

    // Read without signing in on a machine of one's own. Where workers are sealed, it is a customer's: their calendar and the
    // names of their workers were readable by anything on it (security, 2026-12-27).
    let here = sealed_routes::signed_in_only_where_sealed(&state, customer_isolation::mode() == customer_isolation::Mode::Enforce, Router::new()
        .route("/api/debug/tmux", axum::routing::get(health::debug_tmux))
        // The terminal-scan loop's last pass (AF-80): which lanes were demoted
        // off pane-scraping and on what basis, so a skip leaves a trace instead
        // of reading as a scan that found nothing (ethos rule 4, the D1 "scan"
        // deviation). Advertised in ethos.md and the job registry but unrouted
        // until now. Public like its debug siblings (lane names and timings).
        .route("/api/debug/scan", axum::routing::get(health::debug_scan))
        .route("/api/debug/sse", axum::routing::get(debug_sse))
        .route("/api/debug/send-profile", axum::routing::get(send_profile::debug_send_profile))
        .route(
            "/api/debug/downtime",
            axum::routing::get(health::debug_downtime),
        )
        // Per-session logging health + a computed stale verdict (AMUX-2628).
        // Public like its debug siblings: session names and byte counts only.
        .route(
            "/api/debug/logs",
            axum::routing::get(session_verbs::debug_logs),
        )
        // Compaction generations per lane (AMUX-3742): the instrument that
        // could not express "amux claude performs worse than raw claude".
        // Public like its debug siblings — lane names and counts only.
        .route(
            "/api/debug/context-health",
            axum::routing::get(session_verbs::debug_context_health),
        )
        // The rust/python ownership registry, readable where a debugging
        // session already looks (ethos rule 4): which families answer
        // natively, which proxy to python and why, and the cutover exit for
        // each. Route names only — nothing secret, so public like its
        // debug sibling above.
        .route(
            "/api/debug/boundary",
            axum::routing::get(py_proxy::boundary),
        )
        // Legacy-port retirement counter (ethos rule 4): "can we stop
        // answering 8822 yet?" as a number rather than a guess — hit count,
        // which IPs/user-agents are still calling it, and the exit condition
        // in the payload itself. Public like its debug siblings.
        .route(
            "/api/debug/legacy-port",
            axum::routing::get(crate::legacy_port::debug),
        )
        .merge(invariants_api::routes())
        .merge(dependency_audit::routes())
        .merge(crate::runtime_jobs::board_drive::routes())
        .merge(crate::runtime_jobs::autofix::routes())
        .merge(crate::runtime_jobs::storage::routes())
        // Every internal background job, its last tick, and a status that can
        // say STALLED (AMUX-2703). Public like its debug siblings: job names
        // and timings only.
        .merge(crate::runtime_jobs::registry::routes())
        // The routing truth (AMUX-2610): the ROUTE_TABLE as JSON, so "is X
        // routed, with which methods" is a GET, not a grep. Public like its
        // debug siblings (route names only, nothing secret).
        .route(
            "/api/debug/routes",
            axum::routing::get(request_log::debug_routes),
        )
        // Public: calendar fetchers (Google/Apple) cannot send bearer tokens.
        .route("/api/calendar.ics", axum::routing::get(calendar::ics_feed)));

    let app = Router::new()
        // Public: the PWA shell + health must load before auth happens.
        .route("/health", axum::routing::get(health::health))
        // ALIAS. `/health` is the only diagnostic NOT under `/api/`, and every
        // sibling — /api/health/invariants, /api/debug/*, /api/logs/* — is, so
        // lanes guess `/api/health` and get a 404. Measured in the 2026-08-30
        // sweep: 20 of them in 24h from loopback curl, in irregular bursts of
        // 3-5, which is the signature of an agent typing it by hand rather than
        // a poller. Nothing was broken and nothing was learned; each lane just
        // paid a round trip and moved on.
        //
        // The honest path should be the easy path (ethos rule 6), and one route
        // is cheaper than 20 lanes each remembering an exception.
        .route("/api/health", axum::routing::get(health::health))
        .merge(here)
        // Dynamic manifest: PWA name/color follow the branding prefs (the
        // static file is the fallback inside the handler).
        .route("/manifest.json", axum::routing::get(branding::manifest))
        // Public: Google's OAuth redirect carries no bearer token. Python
        // admits it via the localhost auth bypass; require_bearer has no
        // such bypass, so the callback must sit outside it (single-use
        // server-minted state is the guard).
        .merge(gmail_auth::callback_routes_with(gmail_ctx))
        // Same rationale: the connectors broker's callback receives provider
        // redirects (Google/Slack), which cannot carry a bearer.
        .merge(connectors::callback_routes_with(connector_ctx))
        // Public local invite landing + acceptance. A successful POST installs
        // a revocable member cookie; the outer identity layer below resolves
        // it before auth and request logging.
        .merge(org::public_routes())
        // Single sign-on, the second-factor page and SCIM provisioning
        // (governance PR 20): each authenticates for itself (single-use
        // state + PKCE, the caller's own session, the provider's SCIM token).
        .merge(sso::public_routes())
        .merge(mfa::public_routes())
        .merge(scim::public_routes())
        // Copied file links (/f/<path>) and the file that lets the iOS app
        // claim them; neither reveals anything (deep_links.rs).
        .merge(deep_links::public_routes())
        // The Mac app's sign-in through the person's browser; each handler
        // checks the owner for itself (desktop_handoff.rs).
        .merge(desktop_handoff::public_routes())
        // What amux can do, for an agent pointed at it: the guide and the family
        // index as markdown (no data in it, so no login). The API and MCP halves
        // are behind auth with everything else (discover.rs).
        .merge(discover::public_routes())
        // The ChatGPT app (AMUX-5396): /mcp and its OAuth server. Outside
        // require_bearer on purpose; each route authenticates for itself and
        // the loopback bypass earns nothing here (chatgpt_app.rs, trust rule).
        .merge(chatgpt_app::public_routes())
        .merge(connection::routes(
            crate::config::ServerConfig::from_process_env().tls_dir(),
        ))
        .route(
            "/api/_clear_sw",
            axum::routing::get(static_files::clear_sw_landing),
        )
        // Standalone pages (/pages/<name>) check owner access in the handler,
        // the same check the dashboard shell's bootstrap uses.
        .merge(pages::view_routes())
        .merge(static_files::routes())
        .merge(protected)
        .with_state(state);

    // Legacy route aliases (RR-0018a): /api/sessions/* rewrites to
    // /api/workers/* BEFORE routing, so the rewrite must wrap the finished
    // router. Auth is inside the wrapper — legacy paths are exactly as
    // protected as canonical ones.
    let app = aliases::alias_layer(app);

    // A 405 MUST SAY SO IN ITS BODY (AF-211).
    //
    // axum's method-not-allowed is `405` + `allow:` + a ZERO-LENGTH body, which
    // is correct HTTP and invisible to every recipe in this repo: CLAUDE.md's
    // documented idiom is `curl -sk <url>`, with no `-i`, so a wrong method
    // prints nothing at all. Measured 2026-08-24 on `GET /api/git/staged-guard`
    // (POST-only): zero bytes out, and the natural reading of silence is "no
    // such endpoint" rather than "wrong verb". That is the empty-grep shape in
    // ethos rule 7, produced by the server instead of by the prober — and the
    // answer was sitting in a header the idiom never shows.
    //
    // Wrapped rather than added per-route so it covers routes nobody has
    // written yet; a `method_not_allowed_fallback` on the builder would apply
    // only to what was registered before the call, which is the same
    // exemption-list trap as ethos rule 1.
    //
    // Synthesizes ONLY into an empty body: a handler that returned its own 405
    // with prose knows more than this layer does and must not be overwritten.
    let app = app.layer(axum::middleware::from_fn(explain_method_not_allowed));
    // A browser acting for another site may not change anything (cross_site.rs):
    // on amux Cloud every server is under amux.io, so the door cookie alone
    // would let one customer's page act on another's server.
    let app = app.layer(axum::middleware::from_fn(cross_site::guard));
    // A chat delegate may only read (AMUX-5432): refused before any handler.
    let app = app.layer(axum::middleware::from_fn(chat_delegate::delegate_read_only));
    // A sidecar reads only its own worker (sidecar_scope.rs; owner, 2026-12-18).
    let app = app.layer(axum::middleware::from_fn_with_state(state_for_sidecars, sidecar_scope::enforce));
    let app = app.layer(axum::middleware::from_fn_with_state(
        store_for_reqlog.clone(),
        interactions::middleware,
    ));
    // What a reviewer's screen reports about a review (decision_record.rs).
    let app = app.layer(axum::middleware::from_fn(decision_record::layer));
    // Every request runs inside its trace (trace.rs): inherited from its
    // `traceparent`, else minted here at the origin. Outside the interaction
    // receipt so the ledger row it writes carries the trace.
    let app = app.layer(axum::middleware::from_fn(trace::layer));

    // Inside compression: the tag names the content, whatever it is sent as (live.rs).
    let app = app.layer(axum::middleware::from_fn(live::layer));

    // Transparent gzip compression for every response whose client sends
    // Accept-Encoding: gzip. Board slim drops from 690KB to 162KB,
    // sessions from 149KB to 21KB, and the SPA shell from 215KB to 46KB.
    // A Craft app's program is sent as it is or already compressed (tools::AsIs).
    let app = app.layer(CompressionLayer::new().compress_when(DefaultPredicate::new().and(tools::may_compress)));

    // Structured request log (AMUX-2605): the OUTERMOST wrap, so every
    // request — including alias-rewritten and fallback paths — is recorded
    // with the RAW path the client sent. Never blocks or fails a request
    // (rows ride a bounded channel to the single-writer store).
    let app = request_log::layer(app, store_for_reqlog);

    // Outermost so verified member headers exist before BOTH auth and the
    // request logger inspect the request. The middleware strips its internal
    // marker before validating the cookie, so clients cannot self-assert it.
    let app = app.layer(axum::middleware::from_fn_with_state(
        state_for_member_identity,
        org::local_member_identity,
    ));
    // Outside even that: a planted sign-in cookie is dropped before anything reads one.
    app.layer(axum::middleware::from_fn_with_state(state_for_cross_site, cross_site::settle))
}

/// Give an empty 405 a body that names the verb it wanted (AF-211).
///
/// The `allow` header is already correct — this renders it where `curl -sk`
/// will actually show it, so "wrong method" stops being indistinguishable from
/// "no such route". Same reason `/api/logs/analyze` annotates 405s with
/// `routed_methods`: that endpoint had to exist because the response itself
/// could not say it.
async fn explain_method_not_allowed(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let res = next.run(req).await;
    if res.status() != StatusCode::METHOD_NOT_ALLOWED {
        return res;
    }
    // Content-Length 0 is what axum's own method fallback emits. Anything else
    // is a handler's deliberate body and is left alone.
    let empty = res
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == "0")
        .unwrap_or(false);
    if !empty {
        return res;
    }
    let allow = res
        .headers()
        .get(header::ALLOW)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let (parts, _) = res.into_parts();
    let body = serde_json::json!({
        "ok": false,
        "error": format!(
            "{method} is not allowed on {path} — this route accepts {}",
            if allow.is_empty() { "a different method".into() } else { allow.clone() }
        ),
        "allow": allow,
        "method": method.as_str(),
        "path": path,
        "hint": "GET /api/debug/routes lists every path with the methods it accepts",
    });
    let mut res = (parts.status, axum::Json(body)).into_response();
    // Preserve `allow`, which the reconstruction above drops and which is the
    // half a correct HTTP client reads.
    if let Ok(v) = axum::http::HeaderValue::from_str(&allow) {
        if !allow.is_empty() {
            res.headers_mut().insert(header::ALLOW, v);
        }
    }
    res
}

// ---------------------------------------------------------------------------
// GET /api/identity — cloud user info + auth-config introspection, NATIVE
// (python source: amux-server.py:73349-73385; placeholder set py:77268-77283).
// The SPA's `_initIdentity` calls this at boot (app.js:568); it 404'd on the
// rust origin. Lives here rather than a module because it is a single
// handler over config this server already loads.
// ---------------------------------------------------------------------------

/// Python's `_PLACEHOLDER_API_KEYS` (py:77268), verbatim: obvious
/// template/dummy values that must not count as "a key is configured".
const PLACEHOLDER_API_KEYS: &[&str] = &[
    "changeme",
    "change-me",
    "change_me",
    "your-api-key",
    "your_api_key",
    "your-key",
    "yourkey",
    "your_key_here",
    "your-key-here",
    "your-api-key-here",
    "placeholder",
    "dummy",
    "example",
    "sample",
    "test",
    "test-key",
    "testkey",
    "replace-me",
    "replace_me",
    "xxx",
    "xxxx",
    "sk-ant-xxx",
    "sk-ant-your-key",
    "sk-ant-example",
    "sk-ant-placeholder",
];

/// The 500 every API module was spelling for itself (AMUX-2919).
///
/// Fourteen identical private copies, in two spellings — half via a local
/// `err()`, half constructing the tuple inline — all producing exactly
/// `500 {"error": "<display>"}`. Identical output, so unlike `truthy` below
/// this one really was duplication rather than divergence. Shared so the error
/// SHAPE cannot drift per-module: a client parsing `.error` should not have to
/// care which family answered.
pub(crate) fn internal(e: impl std::fmt::Display) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(serde_json::json!({ "error": e.to_string() })),
    )
        .into_response()
}

/// Should this request declare itself legitimately slow (AMUX-3818)?
///
/// PER-REQUEST, NOT PER-ROUTE — the rule `x-amux-slow-ok` (AMUX-3513) was built
/// on, and the reason to use it here rather than exempt a path. An endpoint that
/// calls a model is only slow BECAUSE of the model on the calls where the model
/// was slow; the same handler answering in 200ms with a cached or trivial reply
/// must stay measured, and so must one where amux itself burned five seconds
/// around a fast model call.
///
/// So: declare only when the external call actually DOMINATED. Both conditions
/// are load-bearing. The share test is what keeps amux's own time measured — a
/// 6s model inside an 11s request leaves 5s that is amux's fault and must still
/// file. The floor stops a 3ms request declaring anything, which would put a
/// permanent exemption on the route by another name.
pub(crate) fn dominated_by_external(total_ms: u128, external_ms: u128) -> bool {
    total_ms >= 1_000 && external_ms * 10 >= total_ms * 7
}

/// Stamp a response as REQUESTED latency, naming what consumed the time.
///
/// The reason string is truncated to 40 chars by the request log, and it is the
/// only thing a human sees when asking why a slow request was not filed — so it
/// carries the measured external time rather than a bare label. An exclusion
/// that cannot say what it excluded on is the ethos-4 shape this whole
/// mechanism exists to avoid.
/// Bound a caller-supplied verb before it becomes a response header (AMUX-4779).
///
/// The value comes straight from the request body, so it is capped and stripped
/// to a safe charset. A header value cannot carry a newline, and an unbounded
/// one would let a caller widen every request-log row it touches. Anything that
/// is not `[A-Za-z0-9_-]` is dropped rather than escaped: the point is to group
/// rows by verb, and a verb that needs escaping is not one of the seven.
pub(crate) fn truncate_verb(v: &str) -> String {
    v.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect()
}

pub(crate) fn slow_ok(mut r: axum::response::Response, why: &str) -> axum::response::Response {
    if let Ok(hv) = axum::http::HeaderValue::from_str(why) {
        r.headers_mut().insert("x-amux-slow-ok", hv);
    }
    r
}

/// Python truthiness for a JSON value ({} , "" , [] , 0 falsy) — identity's
/// `oauthAccount` check and scope's `if items:` gate share it.
pub(crate) fn py_truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

/// Recent client-debug beacons, newest last. Bounded so a chatty client cannot
/// grow it without limit.
///
/// This ring is VOLATILE and the GET says so in its own response rather than
/// letting a reader assume otherwise: the builder swaps the running binary
/// whenever anyone commits, which clears it. That is acceptable HERE and would
/// not be for state anything decides on — the durable copy is the INFO log line
/// written on every POST, and this ring exists so a session can ask a question
/// instead of grepping. Do not promote it to a source of truth without giving
/// it a table (D1: "in-memory state is fiction").
/// GET /api/debug/sse — is the realtime backbone actually carrying the fleet?
///
/// AF-262. `crates/amux-dashboard/CLAUDE.md (Realtime)` states the failure mode plainly:
/// clients declare SSE stale after 18s of silence and FALL BACK TO POLLING,
/// and the fallback fetches both sessions and board. So an SSE degradation
/// shows up as a rise in ordinary poll traffic, which is indistinguishable
/// from "more browser tabs are open" — and it was, on 2026-08-27, when a 63%
/// rise in `/api/sessions` with 90% of it unattributed could not be attributed
/// to either cause because nothing anywhere counted SSE.
///
/// JOINED ON PURPOSE, rather than shipped as two numbers in two places. The
/// server knows how many streams are attached; only the CLIENT knows it gave
/// up and started polling. Either alone leaves the question open — a low live
/// count could be a quiet night, and stale-reconnect beacons could be one bad
/// phone. Together they separate "nobody is connected" from "everybody
/// reconnects constantly" from "healthy". That is rule 4's second layer: the
/// discriminator has to reach the reader in one place they already look.
async fn debug_sse(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::Json<serde_json::Value> {
    let (live, opened) = crate::api::sse::conn_stats();
    let since_h: f64 = q
        .get("since_h")
        .and_then(|v| v.parse().ok())
        .unwrap_or(24.0);
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
        - since_h * 3600.0;
    // The client half: stale-reconnect beacons already ride /api/client-debug,
    // which is the existing primitive for "the browser wants to tell the server
    // something". No new endpoint, no new store.
    // AF-320: the Err arm below returns `stale_reconnects: 0`, which is
    // indistinguishable from a healthy backbone — the precise failure this
    // endpoint's own note spends a paragraph warning about in the OTHER
    // direction. `scanned` is the beacon population; None means the ring could
    // not be read at all.
    let (stale, sample, scanned) = match CLIENT_DEBUG_RING.lock() {
        Ok(ring) => {
            let scanned = ring.len();
            let hits: Vec<&serde_json::Value> = ring
                .iter()
                .filter(|v| {
                    v.get("kind").and_then(|k| k.as_str()) == Some("sse-stale-reconnect")
                        && v.get("ts")
                            .and_then(serde_json::Value::as_f64)
                            .unwrap_or(0.0)
                            >= cutoff
                })
                .collect();
            let n = hits.len();
            (
                n,
                hits.into_iter().rev().take(5).cloned().collect::<Vec<_>>(),
                Some(scanned),
            )
        }
        Err(_) => (0, Vec::new(), None),
    };
    let body = serde_json::json!({
        "live_connections": live,
        "opened_total": opened,
        // opened >> live within one process is reconnect churn, which is the
        // shape a degrading backbone makes.
        "reconnect_churn_ratio": if live > 0 { opened as f64 / live as f64 } else { 0.0 },
        // Live-view invalidate keys this process published (api/live.rs), per
        // key; null when the counter could not be read.
        "live_invalidates": crate::api::live::stats(),
        "stale_reconnects": stale,
        "stale_window_h": since_h,
        "recent_stale_beacons": sample,
        // VOLATILE, and said out loud rather than left to be assumed: the
        // builder swaps this binary on every commit and every SSE connection
        // dies with it, so both counters are per-PROCESS. A zero here after a
        // deploy is a restart, not an outage — read /health `uptime_s` beside
        // it. (D1: in-memory state is fiction; this is a gauge, not a source of
        // truth, and it is not allowed to become one without a table.)
        // A ZERO HERE MEANS TWO THINGS UNTIL CLIENTS HAVE THE BEACON, and saying so
        // is the point (AF-253). The client half shipped in app.js; a browser only
        // starts sending it after the ping's APP_VER mismatch has driven it to
        // self-reload. So `stale_reconnects: 0` immediately after a deploy means
        // "no client running the beacon build has gone stale yet", NOT "SSE is
        // healthy" — and those are the two states this whole card exists to
        // separate. `live_connections` is the discriminator: clients attached to
        // THIS process have already reloaded onto this build.
        "note": "per-PROCESS and volatile — the builder restarts this binary on every \
                 commit and all SSE connections die with it. Read /health uptime_s beside \
                 a low live_connections before calling it an outage. stale_reconnects \
                 counts client beacons in the volatile /api/client-debug ring (cap 500), \
                 so it undercounts on a busy day rather than over — AND it only counts \
                 clients running an app.js that HAS the beacon, so a 0 shortly after a \
                 deploy is a ramp-up, not a verdict. live_connections is the \
                 discriminator: those clients are on this build.",
    });
    axum::Json(match scanned {
        Some(n) => crate::api::measured::measured(body, n),
        None => crate::api::measured::unmeasured(
            body,
            "the client-debug ring could not be locked, so stale_reconnects counted nothing \
             — this zero is the absence of a measurement",
        ),
    })
}

static CLIENT_DEBUG_RING: std::sync::Mutex<Vec<serde_json::Value>> =
    std::sync::Mutex::new(Vec::new());

/// UI-STUCK SIGNALS (owner, 2026-10-29: "make sure we have verbose logging,
/// profiling, monitoring etc. in amux so we can automatically identify these
/// bugs and fix them via a sweep"). The verdicts a client sends when a control
/// or a view stayed stuck: a button held disabled, a request whose receipt
/// never settled, a microphone nobody answered. Counted per verdict for the
/// life of this process, outside the 500-entry ring that routine beacons
/// churn through in minutes, logged at WARN so /api/logs/analyze groups them,
/// and read by the invariant `ui.controls_do_not_stick`.
pub(crate) const UI_STUCK_VERDICTS: &[&str] = &[
    "composer_send_stuck", "press_busy_released_unsettled", "interaction_ack_timeout",
    "interaction_ack_failed", "interaction_ack_slow", "mic_permission_slow",
    "outbox_replay_lock_stalled", "attachment-save-stalled", "history_failed", "task_toggle_unmatched",
    "outbox_flight_stalled", "message_queue_stalled_sent_direct", "outbox_upload_list_timeout",
];
type StuckTally = crate::invariants::checks::StuckRows;
static UI_STUCK: std::sync::Mutex<StuckTally> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Every stuck-UI verdict seen since this process started, or None when the
/// tally could not be read (so the invariant says unmeasured, not clear).
pub(crate) fn ui_stuck_snapshot() -> Option<StuckTally> {
    UI_STUCK.lock().ok().map(|t| t.clone())
}
/// Whether a stuck-UI beacon counts toward `ui.controls_do_not_stick`.
///
/// A HIDDEN TAB IS NOT A STUCK CONTROL (AF-1031). The invariant's claim is
/// that no client reports a control or view that stayed stuck; in a tab
/// nobody is looking at there is no control to see, and WebKit throttles a
/// hidden tab's IndexedDB and timers, so its outbox reads time out on their
/// own (about 650 of 2,500 outbox reports on 2026-10-29 carried hidden=1).
/// One such report from a background tab failed the fleet invariant and
/// filed a card. The tab retries when it is shown, and a stall that a person
/// can see arrives with hidden=0. Still logged, at INFO, with the reason.
///
/// A BOUNDED WAIT THAT RECOVERED IS NOT A STUCK CONTROL EITHER (AF-1050). A
/// beacon whose own `waited_ms` is under [`UI_STUCK_MIN_WAIT_MS`] reports a
/// designed recovery: the outbox steals a frozen window's replay lock after
/// 1.5 s and sends (`action:"stole"`), and storage already known dead is given
/// 250 ms before the pass goes on. On 2026-10-30, after AF-1008 shipped, those
/// two were 19 of the 22 reports keeping this invariant red, all from one Mac
/// app. Every other stuck verdict waits 3 s or more (storage steal 3 s, queue
/// 3 s, attachment save 8 s, delivery steal 30 s), and a first storage timeout
/// still holds the send 5 s, so those still count.
pub(crate) fn counts_as_stuck(body: &serde_json::Value) -> bool {
    let hidden = matches!(body.get("hidden"), Some(v) if v.as_i64() == Some(1) || v.as_bool() == Some(true));
    let recovered = body.get("waited_ms").and_then(|v| v.as_i64()).is_some_and(|ms| ms < UI_STUCK_MIN_WAIT_MS);
    !hidden && !recovered
}

/// Below this, a stuck-UI beacon's own wait was a designed recovery (AF-1050).
pub(crate) const UI_STUCK_MIN_WAIT_MS: i64 = 2_000;

const CLIENT_DEBUG_RING_MAX: usize = 500;

/// The client beacons of one `kind` still in the ring, oldest first, or None
/// when the ring could not be read (so a caller can say "unmeasured" rather
/// than report zero). Used by `/api/debug/rt` to join the client half
/// (socket failed, fell back, resynced) with the server's counters.
pub(crate) fn client_debug_of_kind(kind: &str) -> Option<Vec<serde_json::Value>> {
    let ring = CLIENT_DEBUG_RING.lock().ok()?;
    Some(
        ring.iter()
            .filter(|v| v.get("kind").and_then(|k| k.as_str()) == Some(kind))
            .cloned()
            .collect(),
    )
}

/// Beacon kinds that mean the device app itself went down.
fn is_device_crash_kind(kind: &str) -> bool {
    matches!(kind, "ios-crash" | "ios-hang" | "ios-exits" | "ios-webcontent-terminated")
}

#[cfg(test)]
mod device_crash_kind_tests {
    #[test]
    fn crash_kinds_are_warned_and_others_are_not() {
        for k in ["ios-crash", "ios-hang", "ios-exits", "ios-webcontent-terminated"] {
            assert!(super::is_device_crash_kind(k), "{k}");
        }
        for k in ["peek-poll", "nav", "ios", ""] {
            assert!(!super::is_device_crash_kind(k), "{k}");
        }
    }
}

async fn client_debug_post(
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::Json<serde_json::Value> {
    let kind = body
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("?")
        .to_string();
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // The WHOLE body, at INFO. The payload is the entire point of the beacon;
    // logging just `kind` is how 299 of these arrived carrying real device
    // geometry and told us nothing.
    // Which browser INSTANCE, not just which family: the dashboard's stable
    // per-browser id, APP_VER, engine and PWA-standalone (see request_log's
    // `client` column). Empty when a caller predates the header.
    let client = headers
        .get("x-amux-client")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.chars().take(160).collect::<String>())
        .unwrap_or_default();
    tracing::info!(kind = %kind, ua = %ua, client = %client, payload = %body, "client-debug beacon");
    // The iPhone app crashed, hung or was killed (ios/AmuxApp/Sources/
    // CrashReports.swift), or its page process was: at WARN, so the log sweep
    // and /api/logs/analyze count it. The full report is in the INFO line above.
    if is_device_crash_kind(&kind) {
        let verdict = body.get("verdict").and_then(|v| v.as_str()).unwrap_or("");
        tracing::warn!(kind = %kind, verdict, client = %client, measured = true, n_considered = 1,
            "device app crashed or was killed");
    }

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // A stuck control or view: counted and said at WARN (see UI_STUCK_VERDICTS).
    let verdict = body.get("verdict").or_else(|| body.get("action")).and_then(|v| v.as_str()).unwrap_or("");
    if UI_STUCK_VERDICTS.contains(&verdict) && !counts_as_stuck(&body) {
        let reason = if body.get("waited_ms").and_then(|v| v.as_i64()).is_some_and(|ms| ms < UI_STUCK_MIN_WAIT_MS) {
            "recovered within its bounded wait"
        } else {
            "hidden tab"
        };
        tracing::info!(kind = %kind, verdict, client = %client, measured = true, n_considered = 1,
            payload = %body, reason,
            "client UI stall that a person did not see stuck: logged, not counted (ui.controls_do_not_stick)");
    } else if UI_STUCK_VERDICTS.contains(&verdict) {
        tracing::warn!(kind = %kind, verdict, client = %client, measured = true, n_considered = 1,
            payload = %body, "client UI stuck: a control or view did not settle (ui.controls_do_not_stick)");
        if let Ok(mut t) = UI_STUCK.lock() {
            let e = t.entry(verdict.to_string()).or_insert((0, 0, String::new(), String::new()));
            // A client sends a repeated verdict once a minute with how many
            // identical ones it held back (`suppressed`, app.js _beaconGate).
            e.0 += 1 + body.get("suppressed").and_then(|v| v.as_u64()).unwrap_or(0);
            e.1 = ts;
            e.2 = kind.clone();
            e.3 = client.chars().take(120).collect();
        }
    }
    if let Ok(mut ring) = CLIENT_DEBUG_RING.lock() {
        ring.push(serde_json::json!({ "ts": ts, "kind": kind, "ua": ua, "client": client, "body": body }));
        let n = ring.len();
        if n > CLIENT_DEBUG_RING_MAX {
            ring.drain(0..n - CLIENT_DEBUG_RING_MAX);
        }
    }
    axum::Json(serde_json::json!({"ok": true}))
}

/// `GET /api/client-debug?kind=<k>&limit=<n>` — read back what real devices
/// reported. Answers "what did HIS phone actually measure", which no simulator
/// and no grep on this machine can.
async fn client_debug_get(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::Json<serde_json::Value> {
    let want = q.get("kind").cloned();
    let limit: usize = q
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(50)
        .min(CLIENT_DEBUG_RING_MAX);

    let ring = match CLIENT_DEBUG_RING.lock() {
        Ok(r) => r.clone(),
        Err(_) => Vec::new(),
    };
    let total = ring.len();
    let mut rows: Vec<serde_json::Value> = ring
        .into_iter()
        .filter(|r| match &want {
            Some(k) => r.get("kind").and_then(|v| v.as_str()) == Some(k.as_str()),
            None => true,
        })
        .collect();
    let matched = rows.len();
    if rows.len() > limit {
        rows.drain(0..matched - limit);
    }

    axum::Json(serde_json::json!({
        "beacons": rows,
        "matched": matched,
        "held": total,
        "cap": CLIENT_DEBUG_RING_MAX,
        // Stated, not implied: an empty result here means "nothing since this
        // binary started", NOT "the client never sent one". The builder swaps
        // the binary on any commit. The durable copy is the INFO log line.
        "volatile": true,
        "note": "in-memory since process start; durable copy is the 'client-debug beacon' INFO line in ~/.amux/logs/server-rs.log",
    }))
}

async fn identity(headers: axum::http::HeaderMap) -> axum::Json<serde_json::Value> {
    let email = headers
        .get("x-amux-user-email")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    // has_api_key counts ONLY server.env (python's comment: never
    // Docker-injected process env), and only non-placeholder values.
    let home = std::env::var("AMUX_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".amux")
        });
    let mut has_key_in_env = false;
    let mut base = String::new();
    let mut tok = String::new();
    let env_text_all = std::fs::read_to_string(home.join("server.env")).unwrap_or_default();
    let user_home = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let model_auth = model_auth_status(&env_text_all, &user_home);
    if let Ok(env_text) = std::fs::read_to_string(home.join("server.env")) {
        for l in env_text.lines() {
            let l = l.trim();
            if let Some(val) = l.strip_prefix("ANTHROPIC_API_KEY=") {
                let v = val
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_lowercase();
                if !v.is_empty() && !PLACEHOLDER_API_KEYS.contains(&v.as_str()) {
                    has_key_in_env = true;
                }
            } else if let Some(val) = l.strip_prefix("ANTHROPIC_BASE_URL=") {
                base = val.trim().to_string();
            } else if let Some(val) = l.strip_prefix("ANTHROPIC_AUTH_TOKEN=") {
                tok = val.trim().to_string();
            }
        }
    }
    // A managed upstream (amux cloud's Anthropic proxy) is fully configured
    // auth — never prompt such a workspace for a key (python's comment).
    let has_proxy = !base.is_empty() && !tok.is_empty();
    let has_oauth = std::env::var("HOME")
        .ok()
        .map(|h| std::path::PathBuf::from(h).join(".claude.json"))
        .filter(|p| p.exists())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|v| py_truthy(&v["oauthAccount"]))
        .unwrap_or(false);
    // key_valid/key_error: python serves a CACHED background validation
    // (_api_key_status). This server runs no validator, so it answers what
    // python answers before its first validation — null/"" — rather than
    // inventing a verdict (Invariant 20: never invent state).
    let is_local_member = org::is_verified_local_member(&headers);
    let access_scope = org::local_member_scope(&headers)
        .map(|scope| serde_json::json!({"level": scope.level(), "name": scope.name()}));
    let team = org::local_member_team(&headers);
    axum::Json(serde_json::json!({
        "email": email,
        "is_cloud": !email.is_empty() && !is_local_member,
        "is_local_member": is_local_member,
        "access_scope": access_scope,
        "team": team,
        "has_api_key": has_key_in_env || has_oauth || has_proxy
            || model_auth["claude"]["subscription_token"].as_bool().unwrap_or(false),
        "has_oauth": has_oauth,
        // Any provider at all: an OpenAI key or a Codex sign-in runs Codex workers, so a server
        // with one must not be told "no key" (amux Cloud e2e, 2026-10-18).
        "has_any_model": has_key_in_env || has_oauth || has_proxy || any_model_auth(&model_auth),
        "model_auth": model_auth,
        // Kept out of model_auth: a GitHub sign-in runs no worker. It is what
        // `amux contribute` (Pull from remote on a cloud server) needs.
        "github": {"signed_in": github_signed_in(&user_home)},
        "managed_upstream": has_proxy,
        "key_valid": serde_json::Value::Null,
        "key_error": "",
        "account_url": account_url(&env_text_all, is_local_member),
    }))
}

/// Where the server's owner manages billing and deletes the account. An amux
/// Cloud server gets AMUX_ACCOUNT_URL from its signup (cloud/desktop/bootstrap.sh);
/// a self-hosted one has none. Invited members never see it: the account and its
/// server belong to the person paying.
fn account_url(env_text: &str, is_local_member: bool) -> Option<String> {
    if is_local_member {
        return None;
    }
    env_text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("AMUX_ACCOUNT_URL="))
        .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
        .rfind(|v| v.starts_with("https://"))
}

/// Which model sign-ins this server holds, for the first-run "Connect a model"
/// screen (docs/design/cloud-self-service.md 8.4). Each CLI keeps its own
/// credential in its own store; this only reports presence, never a value.
/// `claude.subscription_token` is `claude setup-token`'s one-year token saved
/// as CLAUDE_CODE_OAUTH_TOKEN; `claude.oauth` is an interactive /login.
pub(crate) fn model_auth_status(env_text: &str, user_home: &std::path::Path) -> serde_json::Value {
    let set = |key: &str| {
        env_text.lines().any(|l| {
            l.trim()
                .strip_prefix(key)
                .and_then(|r| r.strip_prefix('='))
                .map(|v| {
                    let v = v.trim().trim_matches('"').trim_matches('\'').to_lowercase();
                    !v.is_empty() && !PLACEHOLDER_API_KEYS.contains(&v.as_str())
                })
                .unwrap_or(false)
        })
    };
    let nonempty = |p: std::path::PathBuf| std::fs::metadata(p).map(|m| m.len() > 2).unwrap_or(false);
    let claude_oauth = std::fs::read_to_string(user_home.join(".claude.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|v| py_truthy(&v["oauthAccount"]))
        .unwrap_or(false)
        || nonempty(user_home.join(".claude").join(".credentials.json"));
    serde_json::json!({
        "claude": {
            "api_key": set("ANTHROPIC_API_KEY"),
            "subscription_token": set("CLAUDE_CODE_OAUTH_TOKEN"),
            "oauth": claude_oauth,
        },
        "codex": {
            "api_key": set("OPENAI_API_KEY"),
            "signed_in": nonempty(user_home.join(".codex").join("auth.json")),
        },
        "gemini": {
            "api_key": set("GEMINI_API_KEY") || set("GOOGLE_API_KEY"),
            "signed_in": nonempty(user_home.join(".gemini").join("oauth_creds.json")),
        },
    })
}

/// True when `gh` holds a github.com sign-in: its hosts.yml names the host with
/// a user or a token (the token sits in a keyring on a desktop, in the file on
/// a server). Presence only; nothing is read out.
pub(crate) fn github_signed_in(user_home: &std::path::Path) -> bool {
    let dir = std::env::var_os("GH_CONFIG_DIR").map(std::path::PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| user_home.join(".config"))
            .join("gh")
    });
    github_hosts_signed_in(&std::fs::read_to_string(dir.join("hosts.yml")).unwrap_or_default())
}

fn github_hosts_signed_in(hosts: &str) -> bool {
    let mut in_github = false;
    for line in hosts.lines() {
        if !line.starts_with(' ') && !line.trim().is_empty() {
            in_github = line.trim_end() == "github.com:";
        } else if in_github {
            let t = line.trim();
            if (t.starts_with("user:") || t.starts_with("oauth_token:")) && t.split_once(':').is_some_and(|(_, v)| !v.trim().is_empty()) {
                return true;
            }
        }
    }
    false
}

/// True when any provider in a [`model_auth_status`] answer has a credential.
pub(crate) fn any_model_auth(v: &serde_json::Value) -> bool {
    v.as_object().is_some_and(|providers| {
        providers.values().any(|p| p.as_object().is_some_and(|f| f.values().any(|b| b.as_bool() == Some(true))))
    })
}

#[cfg(test)]
mod model_auth_tests {
    use super::{account_url, any_model_auth, model_auth_status};

    #[test]
    fn the_owner_of_a_cloud_server_gets_its_account_page_and_a_member_does_not() {
        let env = "AMUX_AUTH_TOKEN=none\nAMUX_ACCOUNT_URL='https://amux.io/start/billing/?email=a%40b.co'\n";
        assert_eq!(account_url(env, false).as_deref(), Some("https://amux.io/start/billing/?email=a%40b.co"));
        assert_eq!(account_url(env, true), None, "an invited member cannot delete the owner's account");
        assert_eq!(account_url("AMUX_AUTH_TOKEN=none\n", false), None, "self-hosted: no account page");
        assert_eq!(account_url("AMUX_ACCOUNT_URL=javascript:alert(1)\n", false), None, "only an https link");
    }

    #[test]
    fn github_sign_in_is_read_from_gh_hosts_file() {
        use super::github_hosts_signed_in as s;
        assert!(s("github.com:\n    users:\n        tester:\n    git_protocol: https\n    user: tester\n"));
        assert!(s("github.com:\n    oauth_token: gho_fake\n"));
        assert!(!s(""), "no file");
        assert!(!s("github.com:\n    git_protocol: https\n"), "host listed, nobody signed in");
        assert!(!s("ghe.example.com:\n    user: tester\n"), "another host");
    }

    #[test]
    fn an_openai_key_alone_is_a_connected_model() {
        let home = tempfile::tempdir().unwrap();
        assert!(!any_model_auth(&model_auth_status("", home.path())), "nothing set");
        assert!(any_model_auth(&model_auth_status("OPENAI_API_KEY=sk-proj-abc123\n", home.path())));
        assert!(!any_model_auth(&model_auth_status("OPENAI_API_KEY=changeme\n", home.path())), "placeholder");
    }

    #[test]
    fn reports_presence_per_provider_and_ignores_placeholders() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::fs::write(home.path().join(".codex/auth.json"), r#"{"tokens":{"x":1}}"#).unwrap();
        let env = "ANTHROPIC_API_KEY=changeme\nCLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-abc\nGEMINI_API_KEY=\n";
        let v = model_auth_status(env, home.path());
        assert_eq!(v["claude"]["api_key"], false, "placeholder key is not a key");
        assert_eq!(v["claude"]["subscription_token"], true);
        assert_eq!(v["claude"]["oauth"], false);
        assert_eq!(v["codex"]["signed_in"], true);
        assert_eq!(v["codex"]["api_key"], false);
        assert_eq!(v["gemini"]["api_key"], false, "empty value is not a key");
        assert_eq!(v["gemini"]["signed_in"], false);
    }
}

// ---- /api/memory/global ----

fn global_memory_path() -> std::path::PathBuf {
    let home = std::env::var("AMUX_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".amux")
        });
    home.join("memory").join("_global.md")
}

async fn global_memory_get() -> axum::Json<serde_json::Value> {
    let content = std::fs::read_to_string(global_memory_path()).unwrap_or_default();
    axum::Json(serde_json::json!({"content": content}))
}

async fn global_memory_post(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Some(r) = session_verbs::context_write_refused(&headers, "global", "", "memory (global scope)") {
        return r;
    }
    let content = body.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let path = global_memory_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&path, content) {
        Ok(_) => {
            // "Global memory saved: all workers will see it" is the UI's
            // promise. Every worker's composed context is rewritten and the
            // running ones are told to re-read it (session_verbs::refresh_scoped_context).
            let reached = session_verbs::workers_in_scope("global", "");
            let origin = session_verbs::hdr_worker(&headers);
            let live = session_verbs::refresh_scoped_context(&state, &reached, "memory (global scope)", &origin).await;
            axum::Json(serde_json::json!({
                "ok": true,
                "affected_workers": reached,
                "delivered_live": live,
                "takes_effect": session_verbs::SCOPED_CONTEXT_TAKES_EFFECT,
            }))
            .into_response()
        }
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod truthy_reachability {
    /// Does `Number::as_f64()` EVER return None in this build?
    ///
    /// The whole premise of AMUX-2928 was that py_truthy and calendar/email's
    /// truthy disagree on a number that does not fit f64. Worth confirming such
    /// a number can exist here before "fixing" anything — without the
    /// `arbitrary_precision` feature, serde_json stores every number as
    /// u64/i64/f64 and `as_f64()` casts lossily rather than failing.
    #[test]
    fn as_f64_never_none_without_arbitrary_precision() {
        for s in [
            "18446744073709551615",
            "-9223372036854775808",
            "0",
            "1",
            "1.5",
        ] {
            let v: serde_json::Value = serde_json::from_str(s).unwrap();
            let n = v.as_number().expect("parsed as a number");
            assert!(
                n.as_f64().is_some(),
                "{s} produced as_f64() == None — the truthy divergence IS reachable, \
                 and AMUX-2928's fix is a behaviour change after all"
            );
        }
    }
}

#[cfg(test)]
mod slow_ok_tests {
    use super::*;

    /// AMUX-3818: an endpoint whose work IS a model call must declare the wait
    /// as the MODEL's, and only when the model actually took it.
    ///
    /// `/api/orchestrate/plan` measured p50 7.1s against a flat 10s latency
    /// threshold, so ordinary variance on an LLM round-trip files a defect
    /// against amux. The route is not exempted, because the same handler can be
    /// slow for reasons that ARE amux's fault.
    #[test]
    fn only_a_request_the_external_call_dominated_declares_itself_slow() {
        // The filed specimen: 10.9s total, essentially all of it the model.
        assert!(dominated_by_external(10_930, 10_800));
        assert!(dominated_by_external(7_109, 6_900), "the p50 shape too");

        // THE CONTROL THAT MATTERS. A fast model inside a slow request leaves
        // time that is amux's own, and it must STILL be measured — otherwise
        // this is a route exemption wearing a per-request header.
        assert!(
            !dominated_by_external(11_000, 200),
            "5s+ of amux time must still file"
        );
        assert!(
            !dominated_by_external(10_000, 6_000),
            "60% is not dominated"
        );

        // And a fast request declares nothing: a 3ms call stamping the header
        // would put a permanent exemption on the route by another name.
        assert!(!dominated_by_external(3, 3));
        assert!(!dominated_by_external(999, 999), "under the floor");
        assert!(
            dominated_by_external(1_000, 1_000),
            "at the floor, fully external"
        );
    }

    /// The reason string is the only thing a human sees when asking why a slow
    /// request was not filed, so it must carry the measurement rather than a
    /// bare label (ethos rule 4).
    #[test]
    fn the_slow_ok_reason_carries_what_it_was_measured_on() {
        let r = slow_ok(
            axum::response::Response::new(axum::body::Body::empty()),
            "helper-model claude:haiku 6900ms",
        );
        let v = r
            .headers()
            .get("x-amux-slow-ok")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            v.contains("6900ms"),
            "the excluded-on measurement must be in it: {v}"
        );
        assert!(
            v.contains("helper-model"),
            "and what consumed the time: {v}"
        );
    }
}

#[cfg(test)]
mod ui_stuck_hidden_tests {
    /// AF-1031: a stall reported from a hidden tab is not counted; one from a
    /// shown tab, or with no visibility recorded, still is.
    #[test]
    fn a_hidden_tab_stall_does_not_count_as_a_stuck_control() {
        use serde_json::json;
        assert!(!super::counts_as_stuck(&json!({"verdict": "outbox_upload_list_timeout", "hidden": 1})));
        assert!(!super::counts_as_stuck(&json!({"verdict": "outbox_flight_stalled", "hidden": true})));
        assert!(super::counts_as_stuck(&json!({"verdict": "outbox_upload_list_timeout", "hidden": 0})));
        assert!(super::counts_as_stuck(&json!({"verdict": "composer_send_stuck"})), "no visibility recorded still counts");
    }

    /// AF-1050: the outbox's designed recoveries (a 1.5 s lock steal, the 250 ms
    /// dead-storage wait) are not stuck controls; a 5 s first storage timeout,
    /// and every verdict with no wait recorded, still are.
    #[test]
    fn a_bounded_wait_that_recovered_does_not_count_as_a_stuck_control() {
        use serde_json::json;
        assert!(!super::counts_as_stuck(&json!({"verdict": "outbox_replay_lock_stalled",
            "action": "stole", "waited_ms": 1500, "hidden": 0})));
        assert!(!super::counts_as_stuck(&json!({"verdict": "outbox_upload_list_timeout",
            "after_reset": 1, "waited_ms": 250, "hidden": 0})));
        assert!(super::counts_as_stuck(&json!({"verdict": "outbox_upload_list_timeout",
            "after_reset": 0, "waited_ms": 5000, "hidden": 0})));
        assert!(super::counts_as_stuck(&json!({"verdict": "message_queue_stalled_sent_direct", "waited_ms": 3000})));
        assert!(super::counts_as_stuck(&json!({"verdict": "outbox_flight_stalled", "hidden": 0})));
    }
}

#[cfg(test)]
mod public_write_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::sync::Arc;
    use tower::ServiceExt;

    /// The routers merged beside the public debug reads carried two writes: the
    /// nudges switch, which sets CC_STANDING_ORDERS at any scope, and the
    /// on-demand system-job tick. Both answered a LAN or tailnet peer with no
    /// credential. Pinned through the real router, with bodies the handlers
    /// refuse before writing anything, so the old code answers 400/404 here
    /// and never touches the amux home.
    #[tokio::test]
    async fn public_debug_routers_carry_no_unauthenticated_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("w.db")).unwrap();
        let app = crate::api::router(super::AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: Some("test-bearer".into()),
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        });
        let send = |method: &str, uri: &str, body: &str| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        for (method, uri, body) in [
            ("PATCH", "/api/board/nudges", r#"{"level":"worker","name":"","enabled":false}"#),
            ("POST", "/api/system-jobs/no-such-job/run", "{}"),
        ] {
            let st = app.clone().oneshot(send(method, uri, body)).await.unwrap().status();
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{method} {uri} must need the bearer");
        }
        // The reads beside them stay public, as their comments promise.
        let st = app.clone().oneshot(send("GET", "/api/system-jobs", "")).await.unwrap().status();
        assert_ne!(st, StatusCode::UNAUTHORIZED, "GET /api/system-jobs stays public");
    }
}

#[cfg(test)]
#[path = "config_indep_sec1223b.rs"]
mod indep_sec1223b;
