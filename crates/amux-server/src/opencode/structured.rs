//! StructuredCliProtocol (RR-0030): [`AgentProtocol`] over headless
//! structured CLI runs — the orchestrator's ExecuteTask path.
//!
//! One prompt = one child process run in the worker's cwd, speaking the
//! provider's structured stdout format (RR-0028e coverage matrix,
//! docs/provider-coverage.csv):
//!
//! - Claude Code: `claude --print <prompt> --output-format stream-json --verbose`
//! - Gemini CLI:  `gemini -p <prompt> --output-format stream-json`
//! - Codex CLI:   `codex exec --json <prompt>`
//!
//! A reader task per child parses stdout lines via [`super::events`] and
//! broadcasts [`WorkerEvent`]s on the worker's channel. Claude and Gemini
//! streams have no explicit turn-start marker, so the reader inserts
//! `TurnStarted` before the first in-turn event; Codex's literal
//! `turn.started` is passed through and deduplicated.
//!
//! Honest limits of the headless shape, stated rather than faked:
//!
//! - `pause`/`resume` return [`ProtocolError::Rejected`]: a `--print`-style
//!   run has no suspend concept. Faking it (e.g. SIGSTOP silently) would be
//!   state the harness reports but the agent does not have.
//! - `deliver_message` mid-turn returns `Rejected`: there is no stdin
//!   session to inject into. The command queue's `AtTurnBoundary` timing is
//!   the sanctioned retry path (Invariant 34). When idle, a message delivery
//!   IS a new turn, keyed by the durable `HistoryId` (Invariant 29), so a
//!   redelivered message never double-runs.
//! - `cancel` sends a real SIGINT via `/bin/kill` (graceful — the CLIs
//!   checkpoint on SIGINT per the spike), falling back to
//!   [`tokio::process::Child::start_kill`] (SIGKILL) only if that fails.
//!   nix/libc are not workspace deps and adding one for a single signal is
//!   not worth the surface; `kill(1)` is POSIX and already everywhere amux
//!   runs. `kill_on_drop(true)` reaps children if the server itself dies.
//!
//! Idempotency (Invariant 9): a `send_prompt` whose `idempotency_key` was
//! already seen for that worker returns `Ok` without re-spawning — restart
//! reconciliation replays enqueues, and this is what makes the replay safe.
//!
//! CONVERSATION CONTINUITY (AMUX-2613 gap 2): successive turns share the
//! provider's own conversation, not just a cwd. The reader captures the
//! conversation ref from the stream's init-shaped line (claude `system/init
//! session_id`, codex `thread.started thread_id`, gemini `init session_id`)
//! and the next spawn passes it back (`--resume <id>` / `exec resume <id>`).
//! All three verified LIVE on this machine 2026-08-09:
//!
//! - claude 2.1.226: `--print --resume <session_id>` continues the SAME
//!   session id (no fork); memory confirmed (pomegranate probe).
//! - gemini 0.54.4: `--resume <session_id>` works headless with `-p`;
//!   memory confirmed. (The top-level help only mentions index/"latest";
//!   the error text for a bad id names `--resume {uuid}` as supported.)
//! - codex 0.141.0: `exec resume <thread_id> --json` re-attaches the thread
//!   (same thread_id re-emitted). Memory could not be verified live — this
//!   machine's codex quota is exhausted until 2026-08-27 — so codex
//!   continuity rests on the CLI's documented resume contract.
//!
//! A DEAD resume target must not wedge the worker forever: a missing
//! claude session exits 1 emitting only an error `result` (no init), and a
//! missing gemini session exits 42 with no stream at all (both measured).
//! So: refs are only ever (re)captured from init-shaped lines, and a run
//! that was spawned WITH a resume ref, FAILED, and never emitted one is
//! taken as "the target is gone" — the ref is dropped (memory + sink) so
//! the next turn starts fresh instead of failing identically forever.
//! Refs persist in `_amux_conversations` via [`ConversationSink`]
//! (migration 0011), hydrated back at registration by backend::bootstrap,
//! so continuity survives a server restart.

use super::{
    acp, boundary_policy, events, serve, AgentProtocol, AgentState, Prompt, ProtocolError, Result,
};
use amux_core::ids::{HistoryId, TurnId, WorkerId};
use amux_core::protocol::{ExitStatus, Failure, TurnTrace, TurnTraceKind, WorkerEvent};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::broadcast;

/// Which structured CLI a worker speaks. Closed here (unlike the open
/// `ProviderId`) because each variant IS a concrete argv shape this module
/// owns; an unlisted provider simply is not spawnable by this protocol and
/// belongs to the terminal adapter until its structured shape is captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliProvider {
    ClaudeCode,
    GeminiCli,
    CodexCli,
    OpenCode,
}

impl CliProvider {
    /// Binary name resolved via PATH (overridable per worker for tests).
    pub fn binary(&self) -> &'static str {
        match self {
            CliProvider::ClaudeCode => "claude",
            CliProvider::GeminiCli => "gemini",
            CliProvider::CodexCli => "codex",
            CliProvider::OpenCode => "opencode",
        }
    }

    /// The structured CLI for a provider id as stored on worker rows.
    /// `"claude"` is the workers-table default spelling (migration 0003);
    /// the provider registry's canonical id is `"claude-code"` — both map
    /// here so a worker created through either era of the API resolves.
    /// `None` means this protocol cannot drive the provider; such a worker
    /// stays terminal-hosted only and the pump never sees a live session.
    pub fn from_provider_id(id: &str) -> Option<Self> {
        match id {
            "claude" | "claude-code" => Some(CliProvider::ClaudeCode),
            "gemini" => Some(CliProvider::GeminiCli),
            // ollama workers now run `codex --oss --local-provider ollama`, so
            // they emit the same structured events as codex and are handled by
            // the same protocol pump.
            "codex" | "ollama" => Some(CliProvider::CodexCli),
            // `opencode run --format json` (measured v2.0.28) speaks the
            // structured protocol; see events::translate_opencode.
            "opencode" => Some(CliProvider::OpenCode),
            _ => None,
        }
    }

    /// Canonical family name for persistence: the provider registry's
    /// canonical id, stable across the worker-row spellings that map here
    /// ("claude" and "claude-code" are one family). `_amux_conversations`
    /// stores this so hydration can refuse to replay a ref into a DIFFERENT
    /// provider after a worker's provider changes.
    pub fn family(&self) -> &'static str {
        match self {
            CliProvider::ClaudeCode => "claude-code",
            CliProvider::GeminiCli => "gemini",
            CliProvider::CodexCli => "codex",
            CliProvider::OpenCode => "opencode",
        }
    }

    /// The provider-native conversation id carried by one stream line, if
    /// this line is the INIT-shaped one. Deliberately ONLY the init shapes:
    /// claude's bad-resume failure emits an error `result` line that echoes
    /// the DEAD session id (measured 2026-08-09), so matching any line with
    /// a `session_id` would re-capture the very ref whose failure we need
    /// to observe.
    pub fn conversation_ref(&self, line: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let ty = v.get("type").and_then(serde_json::Value::as_str)?;
        let key = match self {
            CliProvider::ClaudeCode => {
                let sub = v.get("subtype").and_then(serde_json::Value::as_str);
                if ty != "system" || sub != Some("init") {
                    return None;
                }
                "session_id"
            }
            CliProvider::GeminiCli => {
                if ty != "init" {
                    return None;
                }
                "session_id"
            }
            CliProvider::CodexCli => {
                if ty != "thread.started" {
                    return None;
                }
                "thread_id"
            }
            CliProvider::OpenCode => {
                // `step_start` is OpenCode's init-shaped line (measured
                // v2.0.28); every line carries the same top-level `sessionID`,
                // but only the opener is treated as init so a later error line
                // can never re-capture a ref (same rule as claude's bad-resume
                // result, and it also means a dead `--session` target is never
                // re-armed).
                if ty != "step_start" {
                    return None;
                }
                "sessionID"
            }
        };
        v.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    /// Argv for one headless prompt run. Flags verified against the
    /// installed binaries on 2026-08-09 (claude 2.1.226, gemini 0.54.4,
    /// codex 0.141.0) — see events.rs for the captured output they produce.
    ///
    /// `model` is the worker's configured model (tier alias or full id);
    /// all three CLIs take `--model`. Pass `None` and the provider's own
    /// default applies — never invent one here (the model choice is the user's,
    /// ethos rule 8). OpenCode's fleet default is resolved one layer up, in
    /// [`WorkerConfig::effective_model`], so both the `run` and `acp`
    /// transports get the same answer.
    ///
    /// `resume` is the conversation ref a previous run reported (see the
    /// module docs' continuity section); None = a fresh conversation.
    fn args(&self, prompt: &str, model: Option<&str>, resume: Option<&str>) -> Vec<String> {
        let mut argv: Vec<String> = match self {
            // --verbose is required for stream-json with --print.
            CliProvider::ClaudeCode => vec![
                "--print".into(),
                prompt.into(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
            ],
            // --approval-mode auto_edit: a HEADLESS gemini turn has no human
            // to approve a write tool, so the default mode hangs FOREVER on
            // any task that edits a file (verified live, RR-0085: default
            // hung >90s on a one-line write; auto_edit finished in ~10s).
            CliProvider::GeminiCli => vec![
                "-p".into(),
                prompt.into(),
                "--output-format".into(),
                "stream-json".into(),
                "--approval-mode".into(),
                "auto_edit".into(),
            ],
            // --skip-git-repo-check: codex refuses to run outside a git repo
            // otherwise. The orchestrator chose the cwd deliberately, and a
            // headless run cannot answer the interactive refusal.
            //
            // Continuation is a SUBCOMMAND here (`exec resume <id> <prompt>`),
            // not a flag, so the whole argv reshapes when resuming.
            CliProvider::CodexCli => match resume {
                Some(thread) => vec![
                    "exec".into(),
                    "resume".into(),
                    "--json".into(),
                    "--skip-git-repo-check".into(),
                    thread.into(),
                    prompt.into(),
                ],
                None => vec![
                    "exec".into(),
                    "--json".into(),
                    "--skip-git-repo-check".into(),
                    prompt.into(),
                ],
            },
            // `opencode run [flags] <message...>`. Assembled COMPLETELY here
            // (resume spelling is `--session`, the prompt is positional last),
            // so the shared tail below skips OpenCode.
            //
            // `--auto` is required for an unattended run: it auto-approves the
            // permissions that are not explicitly denied, so a write tool does
            // not hang waiting for a human (the same reason the gemini arm sets
            // `--approval-mode auto_edit`).
            //
            // Continuity: `--session <id>` continues that session, or CREATES it
            // if it does not exist (measured), so a stale ref starts a fresh
            // conversation under the same id rather than failing forever.
            CliProvider::OpenCode => {
                let mut argv = vec![
                    "run".into(),
                    "--format".into(),
                    "json".into(),
                    "--auto".into(),
                ];
                if let Some(r) = resume {
                    argv.push("--session".into());
                    argv.push(r.into());
                }
                if let Some(m) = model {
                    argv.push("--model".into());
                    argv.push(m.into());
                }
                argv.push(prompt.into());
                argv
            }
        };
        // OpenCode is fully assembled in its own arm (its resume spelling is
        // `--session` and its prompt is positional), so the shared tail skips
        // it entirely.
        if !matches!(self, CliProvider::OpenCode) {
            // claude + gemini share the flag spelling; codex handled above.
            if !matches!(self, CliProvider::CodexCli) {
                if let Some(r) = resume {
                    argv.push("--resume".into());
                    argv.push(r.into());
                }
            }
            if let Some(m) = model {
                argv.push("--model".into());
                argv.push(m.into());
            }
        }
        argv
    }

    /// Extra env for headless runs. Gemini refuses untrusted directories
    /// with an interactive prompt a headless run cannot answer; the cwd is
    /// the worker's own workspace, chosen by the orchestrator, so trusting
    /// it is stating a fact, not bypassing a control.
    fn envs(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            CliProvider::GeminiCli => &[("GEMINI_CLI_TRUST_WORKSPACE", "true")],
            _ => &[],
        }
    }

    fn translate(&self, line: &str, turn: &TurnId) -> Vec<WorkerEvent> {
        match self {
            CliProvider::ClaudeCode => events::translate_claude(line, turn),
            CliProvider::GeminiCli => events::translate_gemini(line, turn),
            CliProvider::CodexCli => events::translate_codex(line, turn),
            CliProvider::OpenCode => events::translate_opencode(line, turn),
        }
    }
}

/// Persistence seam for conversation refs (module docs' continuity
/// section). The protocol captures refs from streams; WHERE they live
/// durably (`_amux_conversations`, migration 0011) is the server's concern
/// — a trait so tests record calls without a store. Both methods are
/// fire-and-forget: continuity must never block or fail a turn.
pub trait ConversationSink: Send + Sync {
    /// The latest conversation ref a worker's stream reported.
    fn save(&self, worker: &WorkerId, provider_family: &str, conversation_ref: &str);
    /// A resume target proved dead (resumed run failed before init) — drop
    /// the persisted ref so a restart does not hydrate it back.
    fn forget(&self, worker: &WorkerId);
}

/// The instruction-entry key a serve session carries its scoped context
/// under. ONE key, so a recomposition REPLACES the entry instead of
/// accumulating one per launch.
const SCOPED_CONTEXT_KEY: &str = "amux-scoped";

/// Per-worker spawn configuration, registered once per worker.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub provider: CliProvider,
    /// Working directory for every run — the worker's workspace.
    pub cwd: PathBuf,
    /// Override the binary path (tests point this at a fixture-replaying
    /// script; production leaves it `None` and resolves via PATH).
    pub binary: Option<PathBuf>,
    /// The worker's configured model (`_amux_workers.model`), passed as
    /// `--model` on every run. None = whatever
    /// [`WorkerConfig::effective_model`] resolves for the provider.
    pub model: Option<String>,
    /// A persisted conversation ref to resume from (hydrated by
    /// backend::bootstrap from `_amux_conversations`). None = start fresh;
    /// the stream's own init line supersedes this the moment a run starts.
    pub conversation: Option<String>,
}

impl WorkerConfig {
    /// The model this worker's runs actually ask the CLI for.
    ///
    /// The worker's own `model` always wins. Without one, OpenCode is PINNED to
    /// the fleet default ([`super::default_model`]) instead of falling through
    /// to the agent's own choice, which was measured answering `503 Endpoint is
    /// unavailable` on every ACP turn (2026-10-25) — a worker that cannot
    /// answer a prompt is not a worker. Every other provider still passes
    /// NOTHING: its default is decided by its own launch arm, and inventing one
    /// here is the failure [`CliProvider::args`] documents.
    fn effective_model(&self) -> Option<String> {
        resolve_model(
            self.provider,
            self.model.as_deref(),
            &super::default_model(),
        )
    }
}

/// [`WorkerConfig::effective_model`] as a pure function, so the rule can be
/// tested without touching the process environment of every other test.
fn resolve_model(
    provider: CliProvider,
    configured: Option<&str>,
    opencode_default: &str,
) -> Option<String> {
    if let Some(model) = configured.map(str::trim).filter(|m| !m.is_empty()) {
        return Some(model.to_string());
    }
    match provider {
        CliProvider::OpenCode => Some(opencode_default.trim().to_string())
            .filter(|m| !m.is_empty()),
        _ => None,
    }
}

struct WorkerShared {
    /// Who this session belongs to — carried so lifecycle logging names the
    /// worker (a turn that completes invisibly is a diagnosis that cannot
    /// be made; ethos rule 4).
    worker: WorkerId,
    config: WorkerConfig,
    events: broadcast::Sender<WorkerEvent>,
    state: Mutex<AgentState>,
    /// Idempotency keys already accepted (Invariant 9). Inserted only after
    /// a successful spawn, so a failed spawn does not burn the key.
    seen_keys: Mutex<HashSet<String>>,
    /// The live child, present while a turn is running. Held for `cancel`;
    /// the reader task takes it back at EOF to reap the exit status.
    child: Mutex<Option<Child>>,
    paused: std::sync::atomic::AtomicBool,
    reading: std::sync::atomic::AtomicBool,
    /// The provider conversation the NEXT run resumes (continuity, module
    /// docs). Seeded from config, updated from each run's init line.
    conversation: Mutex<Option<String>>,
    /// Durable home for `conversation` (None in tests without a store).
    sink: Option<Arc<dyn ConversationSink>>,
    /// The persistent ACP session for an OpenCode worker (M2), created on the
    /// first turn and reused until the worker is paused/stopped. `None` for
    /// every other provider, and for OpenCode when the transport is disabled.
    acp: tokio::sync::Mutex<Option<Arc<acp::AcpSession>>>,
    /// The serve session for an OpenCode worker (M3), created on the first
    /// turn and reused the same way. Its conversation ref rides the `conversation`
    /// slot above, so a worker can move between transports without losing
    /// continuity. `None` for every other provider.
    serve: tokio::sync::Mutex<Option<Arc<serve::ServeSession>>>,
    /// Whether this worker already has an SSE forwarder feeding `events`
    /// (spawned once on first session acquisition — a second one would
    /// duplicate every event).
    serve_events: std::sync::atomic::AtomicBool,
    /// M7: a model switched at runtime. Outranks the registered model and is
    /// consulted when the next session is created, so "switch now" (a live
    /// session is told) and "switch for later" are one behaviour.
    model_override: Mutex<Option<String>>,
}

impl WorkerShared {
    /// The model the NEXT session should use: a runtime switch wins over the
    /// registered model, which itself falls back to the fleet default.
    fn effective_model_now(&self) -> Option<String> {
        self.model_override
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.config.effective_model())
    }

    fn emit(&self, ev: WorkerEvent) {
        // No receivers is fine — broadcast keeps working when they arrive.
        let _ = self.events.send(ev);
    }

    fn set_state(&self, s: AgentState) {
        *self.state.lock().unwrap() = if self.paused.load(std::sync::atomic::Ordering::SeqCst) {
            AgentState::Paused
        } else {
            s
        };
    }
}

/// The structured-CLI implementation of [`AgentProtocol`].
#[derive(Default)]
pub struct StructuredCliProtocol {
    workers: Mutex<BTreeMap<WorkerId, Arc<WorkerShared>>>,
    /// Shared by every worker registered on this protocol instance.
    sink: Option<Arc<dyn ConversationSink>>,
    /// Transport pin for OpenCode workers (plan D2). `None` = the environment
    /// decides via [`transport_from_env`]; tests pin it explicitly so M1 stays
    /// on `run` and M2 on `acp` regardless of the host's env.
    transport: Option<Transport>,
    /// The serve client to use. `None` = join the box's shared server via
    /// [`serve::ServeClient::from_env`] (explicit env, else the registry
    /// opencode writes — M4); set it when the fleet owns its serve (D1: the
    /// password is captured from the spawn log and handed to
    /// [`serve::ServeClient::connect`]).
    serve_client: Option<serve::ServeClient>,
    /// M3: ONE hub and ONE event reader for the whole protocol (D1: one
    /// reader per serve process, never one per worker). Both are created
    /// lazily on the first serve session and dropped with the protocol.
    serve_hub: Mutex<Option<Arc<serve::ServeEventHub>>>,
    serve_reader: Mutex<Option<serve::EventReader>>,
    /// M6: how a permission ask is answered. `None` = the production default,
    /// [`boundary_policy::active`] (boundaries.toml, with
    /// `AMUX_OPENCODE_BOUNDARIES=0` as the escape hatch). Tests pin a policy so
    /// no test depends on the host's registry.
    approval: Option<Arc<dyn acp::ApprovalPolicy>>,
}

/// How long a worker's ACP session may wait for an ACP turn. Generous — a long
/// task is legitimate — but bounded, so a wedged agent becomes a visible
/// failure instead of a forever-pending turn.
fn acp_turn_timeout() -> std::time::Duration {
    std::env::var("AMUX_OPENCODE_ACP_TIMEOUT_S")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .unwrap_or(acp::DEFAULT_TURN_TIMEOUT)
}

/// Whether OpenCode workers speak ACP. On by default (it is strictly more
/// capable than the one-shot `run` stream); `AMUX_OPENCODE_ACP=0` returns every
/// worker to the M1 transport, which is the escape hatch if ACP misbehaves on a
/// newer CLI.
pub fn acp_transport_enabled() -> bool {
    match std::env::var("AMUX_OPENCODE_ACP") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v == "0" || v == "false" || v == "off" || v == "no")
        }
        Err(_) => true,
    }
}

/// Which transport an OpenCode worker's turns take (plan D2). Replaces the
/// old `uses_acp: bool`, which could only express "ACP or fall back to run" —
/// serve made that a lie about the state space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// M1: one-shot `opencode run --format json` per prompt.
    Run,
    /// M2: the persistent `opencode acp` session.
    Acp,
    /// M3: direct HTTP against `opencode serve`.
    Serve,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Run => "run",
            Transport::Acp => "acp",
            Transport::Serve => "serve",
        }
    }
}

/// The transport `AMUX_OPENCODE_TRANSPORT` asks for (`run` | `acp` | `serve`).
///
/// **Default: `serve` when this box has a shared server to join, `acp`
/// otherwise.** That is the one-server-per-box rule made automatic (measured
/// 2026-10-30: a bare `opencode` is a CLIENT of the single
/// `opencode serve --service`, and only `--standalone`/`acp` spawn private
/// servers — `acp` has no `--server` flag, so it always pays for its own).
///
/// The fallback is bounded and self-announcing: a box with no reachable
/// registry keeps working exactly as it did before, and the reason is logged
/// ONCE with a verdict (the two-fix rule: a silent switch of transport is a
/// diagnosis nobody can make). An explicit value still wins over everything —
/// that is the escape hatch that makes this flip reversible without a rebuild.
pub fn transport_from_env() -> Transport {
    if let Ok(raw) = std::env::var("AMUX_OPENCODE_TRANSPORT") {
        return transport_from_var(Some(raw.as_str()));
    }
    // The M2 escape hatch keeps working: `AMUX_OPENCODE_ACP=0` still sends
    // OpenCode back to the M1 `run` transport, which the module docs promise.
    if !acp_transport_enabled() {
        return Transport::Run;
    }
    let available = serve::shared_service_available();
    if !available {
        warn_no_shared_service();
    }
    transport_default(available)
}

/// The un-pinned transport, as a pure function of "is there a shared server".
/// Split out for the same reason [`transport_from_var`] is: the rule gets
/// tested without `set_var`, which every parallel test would otherwise share.
pub fn transport_default(shared_service_available: bool) -> Transport {
    if shared_service_available {
        Transport::Serve
    } else {
        Transport::Acp
    }
}

/// One warn per process, not per prompt: `transport_from_env` runs on every
/// operation, so a per-call log would bury the fleet in the same line.
fn warn_no_shared_service() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            verdict = "no shared `opencode serve` registered; opencode workers stay on acp \
                       and spawn a private server each",
            hint = "run `opencode service start`, or set AMUX_OPENCODE_SERVICE_URL, or pin \
                    AMUX_OPENCODE_TRANSPORT=acp to silence this",
            "opencode transport gate"
        );
    });
}

/// [`transport_from_env`] as a pure function of the raw value — factored out
/// for the same reason [`resolve_model`] is: a rule that needs `set_var` to be
/// tested is a rule that gets tested against every other test's environment.
/// `None` means "no explicit pin", which production never passes (the un-pinned
/// case is [`transport_default`]); it stays `Acp` so the historical meaning of
/// this function does not move under its callers.
pub fn transport_from_var(raw: Option<&str>) -> Transport {
    let Some(raw) = raw else {
        return Transport::Acp;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "run" => Transport::Run,
        "acp" => Transport::Acp,
        "serve" => Transport::Serve,
        other => {
            tracing::warn!(
                value = %other,
                verdict = "unknown AMUX_OPENCODE_TRANSPORT value; defaulting to acp",
                "opencode transport gate"
            );
            Transport::Acp
        }
    }
}

impl StructuredCliProtocol {
    pub fn new() -> Self {
        Self::default()
    }

    /// A protocol whose captured conversation refs persist through `sink`
    /// (production: the store-backed sink built in lib.rs).
    pub fn with_conversation_sink(sink: Arc<dyn ConversationSink>) -> Self {
        Self {
            workers: Mutex::new(BTreeMap::new()),
            sink: Some(sink),
            transport: None,
            serve_client: None,
            serve_hub: Mutex::new(None),
            serve_reader: Mutex::new(None),
            approval: None,
        }
    }

    /// Force the OpenCode transport on or off (tests). Production leaves it to
    /// `AMUX_OPENCODE_ACP`.
    /// Pin the transport (the M1/M2 test seam, kept so its callers don't
    /// move): `true` → ACP, `false` → run. Production leaves this unset and
    /// lets [`transport_from_env`] decide.
    pub fn with_acp(mut self, enabled: bool) -> Self {
        self.transport = Some(if enabled {
            Transport::Acp
        } else {
            Transport::Run
        });
        self
    }

    /// Pin the transport to any of the three, `serve` included.
    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Pin the serve client (D1: an amux-owned serve hands its captured
    /// password to [`serve::ServeClient::connect`]; the shared service comes
    /// from the environment instead — this is also the seam tests use, so no
    /// test has to reach for `set_var`).
    pub fn with_serve_client(mut self, client: serve::ServeClient) -> Self {
        self.serve_client = Some(client);
        self
    }

    /// Pin how permission asks are answered (tests). Production leaves it unset
    /// and gets [`boundary_policy::active`].
    pub fn with_approval_policy(mut self, policy: Arc<dyn acp::ApprovalPolicy>) -> Self {
        self.approval = Some(policy);
        self
    }

    /// The policy every ask goes through — one place, so ACP and serve cannot
    /// answer the same ask differently.
    fn approval_policy(&self) -> Arc<dyn acp::ApprovalPolicy> {
        self.approval
            .clone()
            .unwrap_or_else(boundary_policy::active)
    }

    /// The transport this worker's turns take. Only OpenCode speaks ACP or
    /// serve, so every other provider is pinned to `run` by construction.
    fn transport(&self, config: &WorkerConfig) -> Transport {
        if config.provider != CliProvider::OpenCode {
            return Transport::Run;
        }
        self.transport.unwrap_or_else(transport_from_env)
    }

    /// Register a worker. Without registration every call fails with
    /// `NoSession`, matching [`super::mock::MockProtocol`]'s contract for a
    /// worker whose process is gone.
    pub fn register(&self, worker: WorkerId, config: WorkerConfig) {
        let (tx, _) = broadcast::channel(256);
        let conversation = config.conversation.clone();
        // The transport is a per-worker decision made ONCE, at registration, and
        // said out loud: a worker whose turns take a different path than its
        // peers must not do so silently (ethos rule 4).
        let transport = self.transport(&config).as_str();
        tracing::info!(
            worker = %worker,
            provider = config.provider.family(),
            transport,
            // Which model a worker will actually run, resolved once. Without
            // this line, "why did this worker answer with a different model
            // than its row says" is unanswerable from the log.
            model = config
                .effective_model()
                .as_deref()
                .unwrap_or("(provider default)"),
            "structured transport selected"
        );
        self.workers.lock().unwrap().insert(
            worker.clone(),
            Arc::new(WorkerShared {
                worker,
                config,
                events: tx,
                state: Mutex::new(AgentState::Idle),
                seen_keys: Mutex::new(HashSet::new()),
                child: Mutex::new(None),
                paused: std::sync::atomic::AtomicBool::new(false),
                reading: std::sync::atomic::AtomicBool::new(false),
                conversation: Mutex::new(conversation),
                sink: self.sink.clone(),
                acp: tokio::sync::Mutex::new(None),
                serve: tokio::sync::Mutex::new(None),
                serve_events: std::sync::atomic::AtomicBool::new(false),
                model_override: Mutex::new(None),
            }),
        );
    }

    /// Whether a worker has a live protocol session. Callers that adopt
    /// existing workers (backend::bootstrap) MUST check this before
    /// register(): re-registering replaces the WorkerShared, which would
    /// silently orphan a running turn's state.
    pub fn is_registered(&self, worker: &WorkerId) -> bool {
        self.workers.lock().unwrap().contains_key(worker)
    }

    fn shared(&self, worker: &WorkerId) -> Result<Arc<WorkerShared>> {
        self.workers
            .lock()
            .unwrap()
            .get(worker)
            .cloned()
            .ok_or_else(|| ProtocolError::NoSession(worker.to_string()))
    }

    /// The one spawn path for both prompts and idle-time message delivery.
    async fn run_prompt(&self, worker: &WorkerId, text: &str, key: String) -> Result<()> {
        self.prompt_with(worker, text, key, false).await
    }

    /// `steering = true` marks a DURABLE message delivery (plan D4): on the
    /// serve transport a busy worker takes it mid-turn with
    /// `delivery:"steer"` instead of rejecting it to the turn boundary. A
    /// fresh `send_prompt` never steers — an unrelated prompt must not land
    /// inside a turn it knows nothing about.
    async fn prompt_with(
        &self,
        worker: &WorkerId,
        text: &str,
        key: String,
        steering: bool,
    ) -> Result<()> {
        let shared = self.shared(worker)?;
        // ACP workers take the persistent-session path (M2), serve workers the
        // HTTP one (M3). The guards inside each are copies of the same rules,
        // so dedupe/paused semantics cannot drift between transports.
        match self.transport(&shared.config) {
            Transport::Acp => return self.run_acp_prompt(shared, text, key).await,
            Transport::Serve => return self.run_serve_prompt(shared, text, key, steering).await,
            Transport::Run => {}
        }

        // Dedupe + busy-check + spawn under the per-worker key lock so two
        // concurrent sends with the same key cannot both spawn. Nothing in
        // this block awaits.
        let (stdout, stderr, turn, resumed_from) = {
            let mut keys = shared.seen_keys.lock().unwrap();
            if shared.paused.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ProtocolError::Rejected(format!(
                    "worker {worker} is paused"
                )));
            }
            if keys.contains(&key) {
                return Ok(()); // Invariant 9: redelivery must not double-run.
            }
            if matches!(*shared.state.lock().unwrap(), AgentState::Working { .. }) {
                return Err(ProtocolError::Rejected(format!(
                    "worker {worker} has a headless turn in progress; \
                     redeliver at the turn boundary"
                )));
            }

            let cfg = &shared.config;
            // Continuity: resume the conversation the last run reported
            // (or the hydrated one). Cloned here, and passed to the reader
            // so a failed resume can be attributed to exactly this ref.
            let resumed_from = shared.conversation.lock().unwrap().clone();
            let program: PathBuf = cfg
                .binary
                .clone()
                .unwrap_or_else(|| PathBuf::from(cfg.provider.binary()));
            let mut cmd = Command::new(&program);
            let model = cfg.effective_model();
            cmd.args(
                cfg.provider
                    .args(text, model.as_deref(), resumed_from.as_deref()),
            )
            .current_dir(&cfg.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
            for (k, v) in cfg.provider.envs() {
                cmd.env(k, v);
            }
            // ETXTBSY retry. `cmd.spawn()` of a JUST-WRITTEN executable can fail
            // with errno 26 ("text file busy") when a CONCURRENT fork elsewhere in
            // this multithreaded process momentarily inherited an open write-fd to
            // that file — the classic multithreaded-fork/exec race. It is exactly
            // why the opencode resume test flaked only on CI (Linux) and never on
            // macOS, red-maining a commit that never touched opencode and blocking
            // the cloud deploy (amux-cloud, 2026-08-13). It is transient by
            // construction (the other fork's exec drops the inherited fd), so a
            // bounded retry clears it. WARN each retry so a NON-transient prod case
            // (a genuinely busy binary) still surfaces in the logs (two-fixes rule).
            //
            // The wait is a SYNCHRONOUS `thread::sleep`, not an `.await`: this
            // whole block runs under the per-worker key lock and must not await
            // (see the block comment above). The sleep is tiny and this path is
            // rare — usually zero retries — so briefly blocking one worker's own
            // send is an acceptable cost for not restructuring the spawn lock.
            let mut child = {
                let mut tries = 0u32;
                loop {
                    match cmd.spawn() {
                        Ok(c) => break c,
                        Err(e) if e.raw_os_error() == Some(26) && tries < 25 => {
                            tries += 1;
                            tracing::warn!(
                                program = %program.display(),
                                tries,
                                "spawn hit ETXTBSY (text file busy) — retrying"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(4));
                        }
                        Err(e) => {
                            return Err(ProtocolError::Transport(format!(
                                "spawn {}: {e}",
                                program.display()
                            )));
                        }
                    }
                }
            };
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProtocolError::Transport("child stdout not captured".to_string()))?;
            let stderr = child.stderr.take();
            *shared.child.lock().unwrap() = Some(child);
            shared
                .reading
                .store(true, std::sync::atomic::Ordering::SeqCst);

            let turn = TurnId::from_ulid(ulid::Ulid::new());
            shared.set_state(AgentState::Working {
                turn: Some(turn.clone()),
                progress: None,
            });
            keys.insert(key);
            (stdout, stderr, turn, resumed_from)
        };

        shared.emit(WorkerEvent::TraceObserved(TurnTrace {
            turn_id: turn.clone(),
            kind: TurnTraceKind::Prompt,
            content: text.to_string(),
        }));
        tokio::spawn(read_stream(shared, stdout, stderr, turn, resumed_from));
        Ok(())
    }

    /// The ACP turn path for OpenCode workers (M2). Same contract as the M1
    /// path — dedupe, paused refusal, busy refusal, `TurnStarted` … — but the
    /// turn runs inside a long-lived `opencode acp` process, so amux also gets
    /// tool events, permission asks and token usage.
    async fn run_acp_prompt(
        &self,
        shared: Arc<WorkerShared>,
        text: &str,
        key: String,
    ) -> Result<()> {
        // The same sync guard the spawn path uses, under the same lock, so two
        // concurrent sends with one key cannot both run.
        let turn = {
            let mut keys = shared.seen_keys.lock().unwrap();
            if shared.paused.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ProtocolError::Rejected(format!(
                    "worker {} is paused",
                    shared.worker
                )));
            }
            if keys.contains(&key) {
                return Ok(()); // Invariant 9: redelivery must not double-run.
            }
            if matches!(*shared.state.lock().unwrap(), AgentState::Working { .. }) {
                return Err(ProtocolError::Rejected(format!(
                    "worker {} has a turn in progress; redeliver at the turn boundary",
                    shared.worker
                )));
            }
            let turn = TurnId::from_ulid(ulid::Ulid::new());
            keys.insert(key.clone());
            shared.set_state(AgentState::Working {
                turn: Some(turn.clone()),
                progress: None,
            });
            turn
        };

        shared.emit(WorkerEvent::TraceObserved(TurnTrace {
            turn_id: turn.clone(),
            kind: TurnTraceKind::Prompt,
            content: text.to_string(),
        }));
        shared.emit(WorkerEvent::TurnStarted {
            turn_id: turn.clone(),
        });

        let session = match self.acp_session(&shared).await {
            Ok(s) => s,
            Err(e) => {
                // The turn never started: un-burn the idempotency key (the M1
                // rule — a failed spawn must not swallow a redelivery), close
                // the turn honestly, and leave the worker idle so the queue can
                // retry at the next boundary.
                shared.seen_keys.lock().unwrap().remove(&key);
                tracing::warn!(worker = %shared.worker, error = %e, verdict = "acp_session_unavailable",
                    "acp session could not be established");
                shared.emit(WorkerEvent::Failed(Failure {
                    reason: format!("acp session unavailable: {e}"),
                    retryable: true,
                }));
                shared.emit(WorkerEvent::TurnCompleted(amux_core::protocol::TurnResult {
                    turn_id: turn.clone(),
                    outcome: format!("failed: {e}"),
                }));
                shared.set_state(AgentState::Idle);
                return Err(e);
            }
        };

        match session.prompt(text, &turn).await {
            Ok(result) => {
                tracing::info!(worker = %shared.worker, turn = %result.turn_id,
                    outcome = %result.outcome, "acp turn completed");
                shared.emit(WorkerEvent::TurnCompleted(result));
                shared.set_state(AgentState::Idle);
                Ok(())
            }
            Err(e) => {
                // An intentional stop is not a failure (mirrors read_stream's
                // paused branch): keep the conversation ref, spend no budget.
                if shared.paused.load(std::sync::atomic::Ordering::SeqCst) {
                    shared.set_state(AgentState::Paused);
                    tracing::info!(worker = %shared.worker, verdict = "acp_turn_stopped_by_pause",
                        "acp turn stopped by worker pause");
                    return Ok(());
                }
                // The turn failed. Whether the SESSION survived decides the
                // worker's state: a live session is idle again; a dead one is
                // exited (never a fake Idle, never a silent hang).
                let dead = session.is_closed();
                tracing::warn!(worker = %shared.worker, error = %e, session_alive = !dead,
                    verdict = "acp_turn_failed", "acp turn failed");
                // ACP delivers a provider error as the prompt request's error
                // object, so the message — not a typed event — is what carries
                // "quota"/"rate limit". Keep M1's mapping rather than degrading
                // a rate limit into a generic failure.
                let reason = format!("acp turn failed: {e}");
                if events::is_rate_limit_message(&reason) {
                    shared.emit(WorkerEvent::RateLimited(amux_core::protocol::RateLimit {
                        kind: amux_core::protocol::RateLimitKind::Unknown,
                        reset_at: None,
                        provider: amux_core::provider::ProviderId::new("opencode"),
                        raw: Some(reason),
                    }));
                } else {
                    shared.emit(WorkerEvent::Failed(Failure {
                        reason,
                        retryable: true,
                    }));
                }
                shared.emit(WorkerEvent::TurnCompleted(amux_core::protocol::TurnResult {
                    turn_id: turn.clone(),
                    outcome: "failed".to_string(),
                }));
                if dead {
                    let mut slot = shared.acp.lock().await;
                    *slot = None;
                    shared.emit(WorkerEvent::Exited(ExitStatus {
                        code: None,
                        signal: None,
                    }));
                    shared.set_state(AgentState::Exited { code: None });
                } else {
                    shared.set_state(AgentState::Idle);
                }
                // The turn RAN (it reached the agent) and failed: the send was
                // accepted, exactly as on the M1 path where a run is spawned and
                // its failure arrives as events. Returning Err here would invite
                // a redelivery that re-runs work the agent may have half done.
                Ok(())
            }
        }
    }

    /// The worker's live ACP session, started on first use. Continuity: a
    /// persisted conversation ref is handed to the handshake, which resumes it
    /// — or reports it gone, in which case the ref is dropped (memory + sink),
    /// exactly like the M1 dead-resume rule.
    async fn acp_session(&self, shared: &Arc<WorkerShared>) -> Result<Arc<acp::AcpSession>> {
        let mut slot = shared.acp.lock().await;
        if let Some(session) = slot.as_ref() {
            if !session.is_closed() {
                return Ok(session.clone());
            }
            *slot = None;
        }
        let cfg = &shared.config;
        let binary = cfg
            .binary
            .clone()
            .unwrap_or_else(|| PathBuf::from(cfg.provider.binary()));
        let resume = shared.conversation.lock().unwrap().clone();
        let mut start = acp::AcpStart::new(
            shared.worker.to_string(),
            cfg.cwd.clone(),
            binary,
            shared.events.clone(),
        );
        start.model = shared.effective_model_now();
        start.resume = resume.clone();
        start.turn_timeout = acp_turn_timeout();
        // M6: boundaries.toml answers the ask. Without this an opencode worker
        // had NO boundary enforcement at all — it has no hooks.
        start.policy = self.approval_policy();
        let (session, handshake) = acp::AcpSession::spawn(start).await?;
        tracing::info!(
            worker = %shared.worker,
            session = %handshake.session_id,
            resumed = handshake.resumed,
            model = handshake.model_applied.as_deref().unwrap_or("(agent default)"),
            "acp session established"
        );
        // Continuity, same shape as the M1 path: the session id is the ref.
        {
            let mut cur = shared.conversation.lock().unwrap();
            *cur = Some(handshake.session_id.clone());
        }
        if let Some(sink) = &shared.sink {
            sink.save(
                &shared.worker,
                shared.config.provider.family(),
                &handshake.session_id,
            );
        }
        if let Some(dead) = &handshake.resume_dropped {
            tracing::warn!(worker = %shared.worker, conversation = %dead,
                "acp resume target was gone; dropped the conversation ref");
            if let Some(sink) = &shared.sink {
                sink.forget(&shared.worker);
            }
        }
        let session = Arc::new(session);
        *slot = Some(session.clone());
        Ok(session)
    }

    // ------------------------------------------------------------------
    // Serve (M3)
    // ------------------------------------------------------------------

    /// The client every serve call goes through: a pinned one when the fleet
    /// owns its serve (D1 — the password captured from the spawn log), else the
    /// box's shared server (M4: explicit env, else opencode's own registry —
    /// which is why no hand-set variable is needed). Failing here names every
    /// source instead of failing later as an opaque connect error.
    fn serve_client(&self) -> Result<serve::ServeClient> {
        if let Some(client) = &self.serve_client {
            return Ok(client.clone());
        }
        serve::ServeClient::from_env().map_err(|e| {
            ProtocolError::Transport(format!("serve transport not configured: {e}"))
        })
    }

    /// ONE hub and ONE event reader for the whole protocol (D1: one SSE
    /// reader per serve process, never one per worker). Created lazily on the
    /// first serve session, so a fleet that never selects `serve` pays
    /// nothing. Dropping the protocol drops the reader with it.
    fn serve_hub(&self) -> Result<Arc<serve::ServeEventHub>> {
        let mut slot = self.serve_hub.lock().unwrap();
        if let Some(hub) = slot.as_ref() {
            return Ok(hub.clone());
        }
        let client = self.serve_client()?;
        let hub = serve::ServeEventHub::new();
        *self.serve_reader.lock().unwrap() = Some(serve::EventReader::spawn(client, hub.clone()));
        *slot = Some(hub.clone());
        tracing::info!(
            verdict = "serve_event_reader_started",
            "one serve SSE reader started for the fleet (M3.2 hub live)"
        );
        Ok(hub)
    }

    /// The worker's serve session, created on first use exactly like the ACP
    /// one: the conversation ref (a `ses_…` id) rides the SAME `conversation`
    /// slot and the same [`ConversationSink`], so continuity is
    /// transport-independent — a worker can switch transports and resume.
    async fn serve_session(
        &self,
        shared: &Arc<WorkerShared>,
    ) -> Result<Arc<serve::ServeSession>> {
        let mut slot = shared.serve.lock().await;
        // M4: the SHARED service can be restarted, and the replacement binds a
        // new random port with a new password. A cached session is bound to the
        // endpoint it was opened against, so reusing it after that is a
        // permanent failure with no way out. Compare first, and reopen when the
        // endpoint moved — resuming by `ses_` ref keeps the conversation, since
        // refs are portable between serve instances (measured 2026-10-30: the
        // shared service answers 200 for a session a different serve created).
        let cached = slot.clone();
        if let Some(session) = cached {
            let discovered = self.serve_client().ok().map(|c| c.base().to_string());
            let stale = matches!(&discovered, Some(base) if base != session.base());
            if stale {
                tracing::warn!(
                    worker = %shared.worker,
                    cached_endpoint = session.base(),
                    discovered_endpoint = discovered.as_deref().unwrap_or("-"),
                    verdict = "serve endpoint changed (service restarted); reopening the session",
                    "serve session endpoint moved"
                );
                *slot = None;
            } else {
                return Ok(session);
            }
        }
        let client = self.serve_client()?;
        let hub = self.serve_hub()?;
        let resume = shared.conversation.lock().unwrap().clone();
        let model = shared.effective_model_now();
        // M9: a session is created with the permission ruleset that makes
        // boundary enforcement possible at all. Without an `ask` rule opencode
        // auto-approves and the policy never sees a call — measured 2026-11-03.
        let permissions = boundary_policy::session_permission_ruleset();
        let actions: Vec<&str> = permissions
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|r| r.get("action").and_then(|v| v.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        if actions.is_empty() {
            tracing::warn!(
                worker = %shared.worker,
                verdict = "boundary_ruleset_empty",
                "no enabled boundary names a tool, so this session asks for nothing and \
                 boundaries are NOT enforced for it",
            );
        } else {
            tracing::info!(
                worker = %shared.worker,
                asks = ?actions,
                verdict = "boundary_ruleset_applied",
                "permission ruleset applied to the new session",
            );
        }
        let (session, opened) = serve::ServeSession::open_with_permissions(
            client,
            &shared.config.cwd,
            model.as_deref(),
            resume.as_deref(),
            Some(&permissions),
        )
        .await?;
        tracing::info!(
            worker = %shared.worker,
            session = %opened.session_id,
            resumed = opened.resumed,
            transport = "serve",
            "serve session established"
        );
        if let Some(dead) = &opened.resume_dropped {
            tracing::warn!(worker = %shared.worker, conversation = %dead,
                "serve resume target was gone; dropped the conversation ref");
            if let Some(sink) = &shared.sink {
                sink.forget(&shared.worker);
            }
        }
        // THE WORKER'S SCOPED CONTEXT rides the SESSION: `OPENCODE_CONFIG_CONTENT`
        // is a per-process launch env, so a shared serve — whose config was
        // loaded before this worker existed — cannot receive it that way (the
        // 2026-10-16 measurement that forced `--standalone` onto TUI lanes).
        // opencode exposes per-session instruction entries and a live probe on
        // 2.2.5 (2026-11-08) showed the model answering from one.
        let isolation = crate::api::session_verbs::session_is_isolated(shared.worker.as_str());
        deliver_scoped_context(
            &session,
            shared.worker.as_str(),
            serve_scoped_context(shared.worker.as_str(), isolation),
            opened.resumed,
        )
        .await;
        // Continuity, same shape as the ACP arm: the session id IS the ref.
        *shared.conversation.lock().unwrap() = Some(opened.session_id.clone());
        if let Some(sink) = &shared.sink {
            sink.save(
                &shared.worker,
                shared.config.provider.family(),
                &opened.session_id,
            );
        }
        // M3.2's hub becomes a production consumer here: one forwarder per
        // session feeds the worker's own channel (the one `AcpStart::new`
        // writes to). Lag detection and backfill marking stay the hub's job.
        if !shared
            .serve_events
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let mut rx = serve::ServeEventHub::subscribe(&hub, &opened.session_id);
            let events = shared.events.clone();
            let worker = shared.worker.clone();
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    let _ = events.send(ev);
                }
                tracing::info!(worker = %worker,
                    verdict = "serve_event_forwarder_closed",
                    "serve SSE forwarder stopped (worker channel closed)");
            });
        }
        let session = Arc::new(session);
        *slot = Some(session.clone());
        Ok(session)
    }

    /// Serve's prompt path: same guard rules as the ACP arm (dedupe under the
    /// key lock, paused rejects, busy rejects) with ONE deliberate difference
    /// (plan D4) — a DURABLE message on a busy worker is admitted with
    /// `delivery:"steer"` instead of being bounced to the turn boundary.
    async fn run_serve_prompt(
        &self,
        shared: Arc<WorkerShared>,
        text: &str,
        key: String,
        steering: bool,
    ) -> Result<()> {
        let turn = TurnId::from_ulid(ulid::Ulid::new());
        let already_running = {
            let mut keys = shared.seen_keys.lock().unwrap();
            if shared.paused.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ProtocolError::Rejected(format!(
                    "worker {} is paused",
                    shared.worker
                )));
            }
            if keys.contains(&key) {
                return Ok(()); // Invariant 9: redelivery must not double-run.
            }
            let busy = matches!(
                *shared.state.lock().unwrap(),
                AgentState::Working { .. }
            );
            if busy && !steering {
                return Err(ProtocolError::Rejected(format!(
                    "worker {} has a turn in progress; redeliver at the turn boundary",
                    shared.worker
                )));
            }
            keys.insert(key.clone());
            if !busy {
                shared.set_state(AgentState::Working {
                    turn: Some(turn.clone()),
                    progress: None,
                });
            }
            busy
        };

        if !already_running {
            shared.emit(WorkerEvent::TraceObserved(TurnTrace {
                turn_id: turn.clone(),
                kind: TurnTraceKind::Prompt,
                content: text.to_string(),
            }));
            shared.emit(WorkerEvent::TurnStarted {
                turn_id: turn.clone(),
            });
        }

        let session = match self.serve_session(&shared).await {
            Ok(s) => s,
            Err(e) => {
                return Err(self.serve_start_failed(
                    &shared,
                    &key,
                    &turn,
                    e,
                    already_running,
                    "session unavailable",
                ));
            }
        };

        // Snapshot the outcome count BEFORE admitting: an `idle` row that
        // appears after this point is this run's, which is how the watcher
        // tells "my run ended" from "old history". If the baseline itself
        // cannot be read, the turn could never be observed — so it never
        // starts, rather than starting unwatchable.
        let baseline = match session.turn_outcomes().await {
            Ok(list) => list.len(),
            Err(e) => {
                return Err(self.serve_start_failed(
                    &shared,
                    &key,
                    &turn,
                    e,
                    already_running,
                    "outcome baseline unreadable",
                ));
            }
        };

        // D4: steer only into a turn that is actually running; a fresh prompt
        // uses `queue`, whose measured behaviour on an idle session is
        // "start it now" (an idle-session steer is NOT measured).
        let admitted = if already_running {
            session.steer(text).await
        } else {
            session.prompt_async(text, serve::Delivery::Queue).await
        };
        match admitted {
            Ok(admitted_id) => {
                tracing::info!(
                    worker = %shared.worker,
                    turn = %turn,
                    admitted = %admitted_id,
                    delivery = if already_running { "steer" } else { "queue" },
                    "serve prompt admitted"
                );
                if !already_running {
                    spawn_serve_turn_watcher(
                        shared,
                        session,
                        turn,
                        baseline,
                        self.approval_policy(),
                    );
                }
                Ok(())
            }
            Err(e) => Err(self.serve_start_failed(
                &shared,
                &key,
                &turn,
                e,
                already_running,
                "prompt admission failed",
            )),
        }
    }

    /// A serve start that never admitted a turn, in the shape the ACP arm
    /// already uses: un-burn the idempotency key so the queue can retry (a
    /// failed start must not swallow a redelivery), classify and report the
    /// failure (M3.6), and — when THIS call opened the turn — close it and
    /// leave the worker `Idle`. A turn that was ALREADY running (a steer that
    /// never landed) is left completely alone: reporting it failed would be
    /// inventing an outcome, which is D3's cardinal sin.
    fn serve_start_failed(
        &self,
        shared: &Arc<WorkerShared>,
        key: &str,
        turn: &TurnId,
        error: ProtocolError,
        already_running: bool,
        what: &str,
    ) -> ProtocolError {
        shared.seen_keys.lock().unwrap().remove(key);
        // M4: a failure with no HTTP status means the SERVER is gone — the
        // cached session is bound to an endpoint that no longer answers, so
        // keeping it would fail every future turn. Drop it and the next attempt
        // rediscovers (and resumes by `ses_` ref). Best-effort by design: if the
        // slot is held, an acquisition is already in flight and will do this.
        if serve::is_server_gone(&error) {
            if let Ok(mut slot) = shared.serve.try_lock() {
                if slot.take().is_some() {
                    tracing::warn!(
                        worker = %shared.worker,
                        stage = what,
                        verdict = "serve server unreachable; dropped the cached session so the \
                                   next turn rediscovers the endpoint",
                        "serve session cache cleared"
                    );
                }
            }
        }
        // M3.6: classify BEFORE reporting. `None` means the server REJECTED
        // us (a `SessionBusyError` while our own state said idle) — not a
        // failure, so no `Failed` event goes out; the queue's turn-boundary
        // retry is the whole handling.
        let event = serve::serve_worker_event(&error);
        tracing::warn!(
            worker = %shared.worker,
            error = %error,
            stage = what,
            classified = match &event {
                Some(WorkerEvent::RateLimited(_)) => "rate_limited",
                Some(WorkerEvent::Failed(_)) => "failed",
                Some(_) => "other",
                None => "rejected (no event; queue retries at the boundary)",
            },
            verdict = "serve turn could not start; key released for retry",
            "serve turn start failed"
        );
        let outcome = match &event {
            Some(WorkerEvent::RateLimited(rl)) => format!(
                "rate limited{}",
                rl.reset_at
                    .map(|t| format!(" until {t}"))
                    .unwrap_or_default()
            ),
            Some(WorkerEvent::Failed(f)) => format!("failed: {}", f.reason),
            _ => format!("rejected: {error}"),
        };
        if let Some(ev) = event {
            shared.emit(ev);
        }
        if !already_running {
            // The turn THIS call opened must close: a `TurnStarted` with no
            // `TurnCompleted` leaves the worker `Working` forever, which is a
            // diagnosis nobody can make (ethos rule 4).
            shared.emit(WorkerEvent::TurnCompleted(amux_core::protocol::TurnResult {
                turn_id: turn.clone(),
                outcome,
            }));
            shared.set_state(AgentState::Idle);
        }
        error
    }
}

/// How often the serve turn watcher asks `/message` whether the turn ended.
/// The cadence is a DESIGN CHOICE (nothing about it is measured) — 1 s is a
/// round trip to localhost, and the alternative (`POST …/experimental/…/wait`)
/// would need a client with no total timeout plus our own outer bound.
const SERVE_TURN_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a serve turn may run before the watcher calls it failed. Mirrors
/// `acp::DEFAULT_TURN_TIMEOUT` (30 min) so both transports fail a wedged agent
/// on the same clock; `AMUX_OPENCODE_SERVE_TIMEOUT_S` overrides it.
fn serve_turn_timeout() -> std::time::Duration {
    std::env::var("AMUX_OPENCODE_SERVE_TIMEOUT_S")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .unwrap_or(acp::DEFAULT_TURN_TIMEOUT)
}

/// What a serve session should carry.
///
/// Split out from the composition so the ISOLATED branch is a pure answer: an
/// isolated worker gets an EMPTY scope — no boundaries block, no roster, no
/// Messages guide — which is the same contract the TUI path enforces by
/// withholding `OPENCODE_CONFIG_CONTENT` (`rules_withheld_isolated`).
fn serve_scoped_context(worker: &str, isolated: bool) -> ScopedContext {
    if isolated {
        return ScopedContext::Withheld;
    }
    let composed = crate::api::session_verbs::compose_worker_context(worker, false);
    if composed.trim().is_empty() {
        ScopedContext::Empty
    } else {
        ScopedContext::Text(composed)
    }
}

/// The scope a serve session should carry, or the reason it carries none.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopedContext {
    /// The worker's composed context, written to the session.
    Text(String),
    /// Nothing to deliver: the worker has no scope.
    Empty,
    /// An isolated worker: the contract says no injected prompts, so nothing is
    /// written AND any earlier entry is removed.
    Withheld,
}

/// Give one serve session its worker's scope, or clear it.
///
/// Split out so it is testable WITHOUT reading the real home: the caller
/// composes (or withholds) the text, this decides what the session does with it.
async fn deliver_scoped_context(
    session: &serve::ServeSession,
    worker: &str,
    scope: ScopedContext,
    resumed: bool,
) {
    let text = match &scope {
        ScopedContext::Text(text) => Some(text.as_str()),
        ScopedContext::Empty | ScopedContext::Withheld => None,
    };
    let (delivered, chars) = match text {
        Some(text) if !text.trim().is_empty() => {
            let chars = text.chars().count();
            match session.set_instructions(SCOPED_CONTEXT_KEY, text).await {
                Ok(()) => (true, chars),
                Err(e) => {
                    // Say so, and name the consequence: the worker runs with the
                    // model's own defaults, not the owner's rules.
                    tracing::warn!(worker, measured = true, n_considered = chars, error = %e,
                        verdict = "opencode_scoped_context_not_delivered",
                        "the shared serve would not take this session's scoped context; \
                         the worker runs without its rules");
                    (false, 0)
                }
            }
        }
        // Scope removed — or withheld from an isolated worker: drop the entry so
        // a stale context cannot keep steering the model. The `ses_` ref and the
        // session's history survive; only the guidance goes.
        _ => match session.clear_instructions(SCOPED_CONTEXT_KEY).await {
            Ok(()) => (false, 0),
            Err(e) => {
                tracing::warn!(worker, measured = true, n_considered = 0, error = %e,
                    verdict = "opencode_scoped_context_clear_failed",
                    "could not clear the session's scoped context");
                (false, 0)
            }
        },
    };
    let verdict = match (&scope, delivered) {
        (ScopedContext::Withheld, _) => "opencode_scoped_context_withheld_isolated",
        (_, true) => "opencode_scoped_context_delivered",
        _ => "opencode_scoped_context_absent",
    };
    tracing::info!(
        worker,
        session = session.session_id(),
        resumed,
        delivered,
        chars,
        isolated = matches!(scope, ScopedContext::Withheld),
        measured = true,
        n_considered = chars,
        verdict,
        "serve session scoped context"
    );
}

/// Find a serve turn's END without inventing one.
///
/// `prompt_async` returns at ADMISSION (D3), so there is no stream to read a
/// close from — and D3 forbids deriving the outcome from the SSE stream
/// anyway. So the watcher polls the durable `GET …/message` list (every
/// request stays bounded by the client's 30 s timeout) until an `idle` row
/// appears that was not in `baseline`, then reports its `outcome`. Bounded by
/// [`serve_turn_timeout`]; on expiry the turn is reported `failed`, never left
/// `Working` forever — a worker that looks permanently busy is a diagnosis
/// nobody can make (ethos rule 4).
fn spawn_serve_turn_watcher(
    shared: Arc<WorkerShared>,
    session: Arc<serve::ServeSession>,
    turn: TurnId,
    baseline: usize,
    policy: Arc<dyn acp::ApprovalPolicy>,
) {
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let timeout = serve_turn_timeout();
        let mut warned = false;
        // M4: consecutive "the server is not answering" reads. One blip must
        // not kill a healthy turn, but a dead endpoint must not be polled for
        // 30 minutes either — see the fail-fast below.
        let mut gone_strikes = 0u32;
        // M6: permission asks answered once each. The serve transport had the
        // wire (M3.4) but nothing drove it, so a tool the worker's opencode
        // config marks `ask` would hang the turn to its timeout — and with
        // `serve` now the default (M4) that was the next worker to be stuck.
        let mut answered: HashSet<String> = HashSet::new();
        // Separate from `warned`: a failed permission poll must not suppress the
        // (different) warning about an unreadable outcome.
        let mut perm_warned = false;
        loop {
            // An ask is a step the agent is BLOCKED on, so this runs on every
            // poll (1s) rather than a slower cadence: the cost is one GET on an
            // empty list, and the alternative is a stalled turn.
            match session.poll_permissions().await {
                Ok(asks) => {
                    for request in asks {
                        if !answered.insert(request.id.clone()) {
                            continue;
                        }
                        match session.answer_permission(&request, policy.as_ref()).await {
                            Ok(reply) => {
                                tracing::info!(
                                    worker = %shared.worker,
                                    turn = %turn,
                                    request = %request.id,
                                    tool = %request.ask.tool,
                                    reply = reply.as_str(),
                                    verdict = "serve permission answered",
                                    "serve permission answered"
                                );
                            }
                            Err(e) => {
                                // A reply that did not land must be retried, not
                                // remembered as answered — otherwise the ask
                                // hangs until the turn times out.
                                answered.remove(&request.id);
                                tracing::warn!(
                                    worker = %shared.worker,
                                    turn = %turn,
                                    request = %request.id,
                                    error = %e,
                                    verdict = "serve permission reply failed; will retry",
                                    "serve permission reply failed"
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    // Not fatal: the turn can still finish without an ask (most
                    // turns never ask). Announce it once per turn.
                    if !perm_warned {
                        perm_warned = true;
                        tracing::warn!(
                            worker = %shared.worker,
                            turn = %turn,
                            error = %e,
                            verdict = "serve permission poll failed; the turn continues",
                            "serve permission poll failed"
                        );
                    }
                }
            }
            match session.turn_outcomes().await {
                Ok(outcomes) => {
                    gone_strikes = 0;
                    if outcomes.len() > baseline {
                        // `data` is newest-first (measured on 2.2.1), so the
                        // first row is the one just written.
                        let outcome = outcomes
                            .first()
                            .cloned()
                            .unwrap_or_else(|| "unknown".to_string());
                        tracing::info!(
                            worker = %shared.worker,
                            turn = %turn,
                            outcome = %outcome,
                            elapsed_s = started.elapsed().as_secs(),
                            verdict = "serve turn completed; outcome read from /message (D3)",
                            "serve turn completed"
                        );
                        shared.emit(WorkerEvent::TurnCompleted(amux_core::protocol::TurnResult {
                            turn_id: turn,
                            outcome,
                        }));
                        shared.set_state(AgentState::Idle);
                        return;
                    }
                }
                Err(e) => {
                    // M4: if the SERVER is gone, spinning until the 30-minute
                    // turn timeout would report "turn exceeded 30m" — a
                    // diagnosis pointing at the model when the truth is the
                    // process. Three consecutive refusals (~3s at the 1s poll)
                    // is enough to call it: one blip must not kill a healthy
                    // turn, and a dead endpoint must not be polled for half an
                    // hour.
                    if serve::is_server_gone(&e) {
                        gone_strikes += 1;
                        if gone_strikes < 3 {
                            tracing::warn!(
                                worker = %shared.worker,
                                turn = %turn,
                                strike = gone_strikes,
                                error = %e,
                                verdict = "serve server not answering; retrying the outcome read \
                                           before failing the turn",
                                "serve outcome read failed"
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            continue;
                        }
                        tracing::error!(
                            worker = %shared.worker,
                            turn = %turn,
                            error = %e,
                            elapsed_s = started.elapsed().as_secs(),
                            verdict = "serve server unreachable mid-turn; turn failed now \
                                       (retryable) instead of polling to the timeout",
                            "serve turn lost its server"
                        );
                        if let Ok(mut slot) = shared.serve.try_lock() {
                            *slot = None;
                        }
                        shared.emit(WorkerEvent::Failed(Failure {
                            reason: format!("serve server unreachable: {e}"),
                            retryable: true,
                        }));
                        shared.emit(WorkerEvent::TurnCompleted(
                            amux_core::protocol::TurnResult {
                                turn_id: turn,
                                outcome: "failed: serve server unreachable".to_string(),
                            },
                        ));
                        shared.set_state(AgentState::Idle);
                        return;
                    }
                    if !warned {
                        warned = true;
                        tracing::warn!(worker = %shared.worker, error = %e,
                            verdict = "serve turn outcome unreadable; polling continues until the turn timeout",
                            "could not read /message for turn outcome");
                    }
                }
            }
            if started.elapsed() > timeout {
                let reason = format!("serve turn exceeded {timeout:?}");
                tracing::error!(worker = %shared.worker, turn = %turn,
                    elapsed_s = started.elapsed().as_secs(),
                    verdict = "serve turn timed out; reported failed, worker returned to idle",
                    "serve turn timed out");
                shared.emit(WorkerEvent::Failed(Failure {
                    reason: reason.clone(),
                    retryable: true,
                }));
                shared.emit(WorkerEvent::TurnCompleted(amux_core::protocol::TurnResult {
                    turn_id: turn,
                    outcome: format!("failed: {reason}"),
                }));
                shared.set_state(AgentState::Idle);
                return;
            }
            tokio::time::sleep(SERVE_TURN_POLL).await;
        }
    });
}

/// Keep the last few stderr lines so a nonzero exit is diagnosable from the
/// Failure it produces (ethos rule 4: never discard the only evidence).
async fn stderr_tail(stderr: Option<ChildStderr>) -> String {
    let Some(stderr) = stderr else {
        return String::new();
    };
    let mut lines = BufReader::new(stderr).lines();
    let mut tail: VecDeque<String> = VecDeque::with_capacity(5);
    while let Ok(Some(line)) = lines.next_line().await {
        if tail.len() == 5 {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    tail.into_iter().collect::<Vec<_>>().join(" | ")
}

/// Reader task: translate stdout lines into events, then reap the child and
/// settle the worker's state. `resumed_from` is the conversation ref this
/// run was spawned with (None = fresh) — see the module docs' continuity
/// section for the dead-target rule it feeds.
async fn read_stream(
    shared: Arc<WorkerShared>,
    stdout: ChildStdout,
    stderr: Option<ChildStderr>,
    turn: TurnId,
    resumed_from: Option<String>,
) {
    struct Reading(Arc<WorkerShared>);
    impl Drop for Reading {
        fn drop(&mut self) {
            self.0
                .reading
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _reading = Reading(shared.clone());
    let stderr_task = tokio::spawn(stderr_tail(stderr));

    let mut lines = BufReader::new(stdout).lines();
    let mut turn_started = false;
    let mut turn_completed = false;
    let mut saw_conversation_ref = false;
    while let Ok(Some(line)) = lines.next_line().await {
        shared.emit(WorkerEvent::TraceObserved(TurnTrace {
            turn_id: turn.clone(),
            kind: TurnTraceKind::ProviderEvent,
            content: line.clone(),
        }));
        // Continuity capture, BEFORE translation (an init line is also a
        // Started event; the two concerns stay independent).
        if let Some(cid) = shared.config.provider.conversation_ref(&line) {
            saw_conversation_ref = true;
            let changed = {
                let mut cur = shared.conversation.lock().unwrap();
                if cur.as_deref() != Some(cid.as_str()) {
                    *cur = Some(cid.clone());
                    true
                } else {
                    false
                }
            };
            if changed {
                tracing::info!(worker = %shared.worker, conversation = %cid,
                    "captured conversation ref for continuity");
                if let Some(sink) = &shared.sink {
                    sink.save(&shared.worker, shared.config.provider.family(), &cid);
                }
            }
        }
        for ev in shared.config.provider.translate(&line, &turn) {
            match &ev {
                WorkerEvent::Started => {}
                WorkerEvent::TurnStarted { .. } => {
                    if turn_started {
                        continue; // provider marker after our insertion
                    }
                    turn_started = true;
                }
                _ => {
                    // Claude/Gemini have no explicit turn-start marker: the
                    // first in-turn event implies it (Invariant 6 — the turn
                    // is first-class, so its start must be an event).
                    if !turn_started {
                        turn_started = true;
                        shared.emit(WorkerEvent::TurnStarted {
                            turn_id: turn.clone(),
                        });
                    }
                }
            }
            match &ev {
                WorkerEvent::Progress(p) => shared.set_state(AgentState::Working {
                    turn: Some(turn.clone()),
                    progress: Some(p.clone()),
                }),
                WorkerEvent::TurnCompleted(r) => {
                    turn_completed = true;
                    // The one place a headless turn's outcome is visible
                    // server-side today (nothing durable subscribes to the
                    // broadcast yet) — log it, or the turn completes
                    // invisibly (ethos rule 4).
                    tracing::info!(
                        worker = %shared.worker,
                        turn = %r.turn_id,
                        outcome = %r.outcome,
                        "structured turn completed"
                    );
                    shared.set_state(AgentState::Idle);
                }
                _ => {}
            }
            shared.emit(ev);
        }
    }

    // stdout closed: reap the child for the real exit status.
    let child = shared.child.lock().unwrap().take();
    let status = match child {
        Some(mut c) => c.wait().await.ok(),
        None => None, // cancel() raced us and the child is being torn down
    };
    let tail = stderr_task.await.unwrap_or_default();
    if !tail.is_empty() {
        shared.emit(WorkerEvent::TraceObserved(TurnTrace {
            turn_id: turn.clone(),
            kind: TurnTraceKind::CommandOutput,
            content: tail.clone(),
        }));
    }

    if shared.paused.load(std::sync::atomic::Ordering::SeqCst) {
        // Intentional interruption is not evidence that the resume target died.
        // Keep its reference, and do not spend the task's failure budget.
        shared.set_state(AgentState::Paused);
        tracing::info!(worker = %shared.worker, verdict = "protocol_turn_paused", "structured turn stopped by worker pause");
        return;
    }

    match status {
        Some(st) if st.success() => {
            if !turn_completed {
                // Exit 0 with no result event (e.g. a clean SIGINT). The
                // turn still ENDED — leaving it open would hang the harness
                // on a boundary that already happened.
                if !turn_started {
                    shared.emit(WorkerEvent::TurnStarted {
                        turn_id: turn.clone(),
                    });
                }
                shared.emit(WorkerEvent::TurnCompleted(
                    amux_core::protocol::TurnResult {
                        turn_id: turn.clone(),
                        outcome: "stream ended without a result event".to_string(),
                    },
                ));
            }
            shared.set_state(AgentState::Idle);
        }
        Some(st) => {
            let code = st.code();
            #[cfg(unix)]
            let signal = std::os::unix::process::ExitStatusExt::signal(&st);
            #[cfg(not(unix))]
            let signal = None;
            let reason = if tail.is_empty() {
                format!("{} exited with {st}", shared.config.provider.binary())
            } else {
                format!(
                    "{} exited with {st}; stderr: {tail}",
                    shared.config.provider.binary()
                )
            };
            tracing::warn!(worker = %shared.worker, reason = %reason, "structured turn failed");
            // Dead resume target (module docs): the run was told to resume,
            // failed, and never emitted an init line — measured shape of a
            // vanished claude session (exit 1, error result only) and a
            // vanished gemini session (exit 42, empty stream). Drop the ref
            // so the next turn starts fresh instead of failing identically
            // forever. Guarded on the ref being UNCHANGED so a concurrent
            // capture is never clobbered. An API failure mid-turn has
            // already re-emitted init, so it never lands here.
            if let Some(from) = &resumed_from {
                if !saw_conversation_ref {
                    let mut cur = shared.conversation.lock().unwrap();
                    if cur.as_deref() == Some(from.as_str()) {
                        *cur = None;
                        tracing::warn!(worker = %shared.worker, conversation = %from,
                            "resume target appears gone; dropping conversation ref \
                             (next turn starts a fresh conversation)");
                        if let Some(sink) = &shared.sink {
                            sink.forget(&shared.worker);
                        }
                    }
                }
            }
            shared.emit(WorkerEvent::Failed(Failure {
                reason,
                retryable: true,
            }));
            shared.emit(WorkerEvent::Exited(ExitStatus { code, signal }));
            shared.set_state(AgentState::Exited { code });
        }
        None => {
            // We could not observe the exit (Invariant 20: never invent a
            // code that was not reported).
            shared.emit(WorkerEvent::Exited(ExitStatus {
                code: None,
                signal: None,
            }));
            shared.set_state(AgentState::Exited { code: None });
        }
    }
}

#[async_trait]
impl AgentProtocol for StructuredCliProtocol {
    async fn send_prompt(&self, worker: &WorkerId, prompt: Prompt) -> Result<()> {
        self.run_prompt(worker, &prompt.text, prompt.idempotency_key)
            .await
    }

    /// Deliver a durable message. Headless CLIs have no mid-turn stdin, so on
    /// `run`/`acp` an idle worker gets the message as a new turn (keyed by the
    /// durable `HistoryId`, so redelivery is idempotent) and a busy worker
    /// rejects — the queue's `AtTurnBoundary` timing retries at the boundary.
    /// On **serve** a busy worker takes it mid-turn instead (`delivery:
    /// "steer"`, plan D4) — that difference is the whole point of M3, and it
    /// is scoped to durable messages only.
    async fn deliver_message(&self, worker: &WorkerId, msg: HistoryId, body: String) -> Result<()> {
        self.prompt_with(worker, &body, msg.to_string(), true)
            .await
    }

    /// Graceful SIGINT via `/bin/kill`; hard-kill fallback. A cancel with
    /// nothing running is Ok — the absence of a turn IS the cancelled state.
    async fn cancel(&self, worker: &WorkerId) -> Result<()> {
        let shared = self.shared(worker)?;
        match self.transport(&shared.config) {
            // ACP: ask the agent to stop the turn with a `session/cancel`
            // notification (measured: it is a notification, not a request). The
            // process stays warm, so the next turn needs no handshake.
            Transport::Acp => {
                let session = { shared.acp.lock().await.clone() };
                let Some(session) = session else {
                    return Ok(()); // nothing running
                };
                session.cancel()?;
                tracing::info!(worker = %worker, verdict = "acp_turn_cancelled",
                    "acp turn cancel requested");
                return Ok(());
            }
            // Serve: POST …/interrupt. `false` (nothing was running) is the
            // same Ok the other arms return for a missing turn; the ack itself
            // is logged inside `ServeSession::interrupt`. The turn's watcher
            // still owns the state transition — it reads the outcome from
            // /message (D3).
            Transport::Serve => {
                let session = { shared.serve.lock().await.clone() };
                let Some(session) = session else {
                    return Ok(()); // no session yet = no turn
                };
                session.interrupt().await?;
                return Ok(());
            }
            Transport::Run => {}
        }
        let pid = shared.child.lock().unwrap().as_ref().and_then(|c| c.id());
        let Some(pid) = pid else {
            return Ok(());
        };
        let sigint_ok = matches!(
            Command::new("kill")
                .args(["-INT", &pid.to_string()])
                .status()
                .await,
            Ok(st) if st.success()
        );
        if !sigint_ok {
            if let Some(child) = shared.child.lock().unwrap().as_mut() {
                child
                    .start_kill()
                    .map_err(|e| ProtocolError::Transport(format!("kill: {e}")))?;
            }
        }
        Ok(())
    }

    /// Pause terminates current work and retains the conversation reference.
    async fn pause(&self, worker: &WorkerId) -> Result<()> {
        let shared = self.shared(worker)?;
        match self.transport(&shared.config) {
            // ACP: cancel the turn and close the process, KEEPING the session id
            // (the conversation ref) so resume continues the same conversation
            // with a fresh process. That is the M1 contract, expressed the ACP way.
            Transport::Acp => {
                shared.paused.store(true, std::sync::atomic::Ordering::SeqCst);
                shared.set_state(AgentState::Paused);
                let session = { shared.acp.lock().await.take() };
                if let Some(session) = session {
                    session.cancel().ok();
                    session.close().await;
                    tracing::info!(worker = %worker, verdict = "acp_session_paused_closed",
                        conversation = %session.session_id(),
                        "paused acp worker closed its session (ref retained)");
                }
                return Ok(());
            }
            // Serve: there is no per-worker process to close (D1: one serve
            // for the fleet), so pause stops the TURN and keeps the session —
            // the same contract with fewer moving parts. A turn watcher still
            // running cannot undo this: `set_state` re-imposes Paused while
            // the flag is up.
            Transport::Serve => {
                shared.paused.store(true, std::sync::atomic::Ordering::SeqCst);
                shared.set_state(AgentState::Paused);
                let session = { shared.serve.lock().await.clone() };
                if let Some(session) = session {
                    session.interrupt().await.ok();
                    tracing::info!(worker = %worker, verdict = "serve_session_paused",
                        session = %session.session_id(),
                        "paused serve worker interrupted its turn (session kept)");
                }
                return Ok(());
            }
            Transport::Run => {}
        }
        let pid = {
            let _keys = shared.seen_keys.lock().unwrap();
            shared
                .paused
                .store(true, std::sync::atomic::Ordering::SeqCst);
            shared.child.lock().unwrap().as_ref().and_then(|c| c.id())
        };
        shared.set_state(AgentState::Paused);
        if let Some(pid) = pid {
            crate::api::session_verbs::terminate_owned_tree(pid as i32, true)
                .await
                .map_err(|e| ProtocolError::Transport(e.to_string()))?;
            // The stream reader owns reaping. Do not acknowledge until the
            // previous turn's process is gone, even if EOF raced the kill.
            for _ in 0..100 {
                if !shared.reading.load(std::sync::atomic::Ordering::SeqCst)
                    && unsafe { libc::kill(pid as i32, 0) } != 0
                {
                    tracing::info!(worker = %worker, verdict = "protocol_pause_stopped", "paused structured worker process stopped");
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            return Err(ProtocolError::Transport(
                "could not confirm paused protocol process stopped".into(),
            ));
        }
        Ok(())
    }

    /// M7: switch the model for subsequent turns, without ending the session.
    ///
    /// Two cases, one behaviour:
    /// - a LIVE session is told now (`POST /api/session/{id}/model`, measured
    ///   204; ACP `session/set_config_option`), so the next turn uses it;
    /// - no live session — the override is remembered and the next session is
    ///   CREATED with it, which is why "switch now" and "switch for later" do
    ///   not need two code paths.
    ///
    /// The override always wins over the registered model, and the log says
    /// which of the two happened, because "the model is still the old one" must
    /// be answerable from the log alone.
    async fn set_model(&self, worker: &WorkerId, model: &str) -> Result<bool> {
        let model = model.trim();
        if model.is_empty() {
            return Err(ProtocolError::Rejected(
                "a model switch needs a non-empty model name".to_string(),
            ));
        }
        let shared = self.shared(worker)?;
        *shared.model_override.lock().unwrap() = Some(model.to_string());

        // A live speak: apply it to the session the next turn will use.
        let serve_session = shared.serve.lock().await.clone();
        let acp_session = shared.acp.lock().await.clone();
        if let Some(session) = serve_session {
            session.set_model(model).await?;
            tracing::info!(
                worker = %shared.worker,
                model,
                transport = "serve",
                live = true,
                verdict = "model switched on the live session; subsequent turns use it",
                "worker model switched"
            );
            return Ok(true);
        }
        if let Some(session) = acp_session {
            session.set_model(model).await?;
            tracing::info!(
                worker = %shared.worker,
                model,
                transport = "acp",
                live = true,
                verdict = "model switched on the live session; subsequent turns use it",
                "worker model switched"
            );
            return Ok(true);
        }
        tracing::info!(
            worker = %shared.worker,
            model,
            transport = self.transport(&shared.config).as_str(),
            live = false,
            verdict = "no live session; the override applies when the next one is created",
            "worker model switched"
        );
        Ok(false)
    }

    async fn resume(&self, worker: &WorkerId) -> Result<()> {
        let shared = self.shared(worker)?;
        match self.transport(&shared.config) {
            // ACP: pause already closed the session, so there is no process to
            // wait on — the next turn restarts it from the retained
            // conversation ref. Serve: pause kept the session warm, so resume
            // is just the flag and the state — nothing to reap either way.
            Transport::Acp | Transport::Serve => {
                shared.paused.store(false, std::sync::atomic::Ordering::SeqCst);
                shared.set_state(AgentState::Idle);
                return Ok(());
            }
            Transport::Run => {}
        }
        let _keys = shared.seen_keys.lock().unwrap();
        if shared.reading.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ProtocolError::Rejected(
                "previous turn is still stopping".into(),
            ));
        }
        shared
            .paused
            .store(false, std::sync::atomic::Ordering::SeqCst);
        shared.set_state(AgentState::Idle);
        Ok(())
    }

    async fn state(&self, worker: &WorkerId) -> Result<AgentState> {
        Ok(self.shared(worker)?.state.lock().unwrap().clone())
    }

    fn events(&self, worker: &WorkerId) -> broadcast::Receiver<WorkerEvent> {
        match self.workers.lock().unwrap().get(worker) {
            Some(shared) => shared.events.subscribe(),
            None => {
                // Same contract as MockProtocol: a dead worker yields a
                // closed channel, so the subscriber sees Closed immediately
                // instead of hanging.
                let (tx, rx) = broadcast::channel(1);
                drop(tx);
                rx
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Conformance tests (RR-0030). The fake-binary tests replay the REAL
// captured provider lines from events.rs through the full spawn -> read ->
// translate -> broadcast path, so they exercise the shipped code path (ethos
// rule 7) without needing provider auth. The real-claude integration test is
// #[ignore]d for CI (no claude auth there); run it locally with:
//   cargo test -p amux-server opencode -- --ignored
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    fn worker_id(tag: &str) -> WorkerId {
        // Distinct fixed ids per test for determinism.
        let base = "01JGXV000000000000000";
        WorkerId::from_ulid(format!("{base}{tag}").parse().unwrap())
    }

    /// Write an executable script that logs each run (for idempotency
    /// assertions), records its argv (for continuity assertions — one
    /// NUL-joined line per run in `<name>.argv`), and replays a fixture
    /// stream on stdout.
    fn fixture_script(
        dir: &std::path::Path,
        name: &str,
        lines: &[&str],
        exit_code: i32,
    ) -> PathBuf {
        let path = dir.join(name);
        let runs = dir.join(format!("{name}.runs"));
        let argv = dir.join(format!("{name}.argv"));
        let mut body = String::from("#!/bin/sh\n");
        body.push_str(&format!("printf x >> '{}'\n", runs.display()));
        body.push_str(&format!(
            "{{ printf '%s\\000' \"$@\"; printf '\\n'; }} >> '{}'\n",
            argv.display()
        ));
        body.push_str("cat <<'FIXTURE_EOF'\n");
        for line in lines {
            body.push_str(line);
            body.push('\n');
        }
        body.push_str("FIXTURE_EOF\n");
        body.push_str(&format!("exit {exit_code}\n"));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn run_count(dir: &std::path::Path, name: &str) -> usize {
        std::fs::read(dir.join(format!("{name}.runs")))
            .map(|b| b.len())
            .unwrap_or(0)
    }

    /// The argv of each recorded run, in order.
    fn recorded_argvs(dir: &std::path::Path, name: &str) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(dir.join(format!("{name}.argv"))).unwrap_or_default();
        raw.lines()
            .map(|l| {
                l.split('\0')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    }

    async fn collect_until_terminal(
        rx: &mut broadcast::Receiver<WorkerEvent>,
        deadline: Duration,
    ) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        let end = tokio::time::Instant::now() + deadline;
        loop {
            let now = tokio::time::Instant::now();
            if now >= end {
                break;
            }
            match tokio::time::timeout(end - now, rx.recv()).await {
                Ok(Ok(ev)) => {
                    let terminal =
                        matches!(ev, WorkerEvent::TurnCompleted(_) | WorkerEvent::Exited(_));
                    out.push(ev);
                    if terminal {
                        break;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Err(_) => break,
            }
        }
        out
    }

    async fn wait_for_state(
        proto: &StructuredCliProtocol,
        worker: &WorkerId,
        pred: impl Fn(&AgentState) -> bool,
    ) -> AgentState {
        for _ in 0..100 {
            let s = proto.state(worker).await.unwrap();
            if pred(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        proto.state(worker).await.unwrap()
    }

    fn prompt(key: &str) -> Prompt {
        Prompt {
            text: "say hi".to_string(),
            idempotency_key: key.to_string(),
        }
    }

    fn kind(ev: &WorkerEvent) -> &'static str {
        match ev {
            WorkerEvent::Started => "started",
            WorkerEvent::TurnStarted { .. } => "turn_started",
            WorkerEvent::Progress(_) => "progress",
            WorkerEvent::Waiting(_) => "waiting",
            WorkerEvent::ToolUsed(_) => "tool_used",
            WorkerEvent::TraceObserved(_) => "trace_observed",
            WorkerEvent::TaskUpdated(_) => "task_updated",
            WorkerEvent::TurnCompleted(_) => "turn_completed",
            WorkerEvent::RateLimited(_) => "rate_limited",
            WorkerEvent::ContextLow(_) => "context_low",
            WorkerEvent::Failed(_) => "failed",
            WorkerEvent::Exited(_) => "exited",
        }
    }

    fn lifecycle_kinds(events: &[WorkerEvent]) -> Vec<&'static str> {
        events
            .iter()
            .filter(|event| !matches!(event, WorkerEvent::TraceObserved(_)))
            .map(kind)
            .collect()
    }

    fn trace_count(events: &[WorkerEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, WorkerEvent::TraceObserved(_)))
            .count()
    }

    #[test]
    fn model_flag_rides_into_argv_only_when_configured() {
        for provider in [
            CliProvider::ClaudeCode,
            CliProvider::GeminiCli,
            CliProvider::CodexCli,
            CliProvider::OpenCode,
        ] {
            let with = provider.args("hi", Some("haiku"), None);
            assert!(
                with.windows(2).any(|w| w == ["--model", "haiku"]),
                "{provider:?}: missing --model haiku in {with:?}"
            );
            let without = provider.args("hi", None, None);
            assert!(
                !without.iter().any(|a| a == "--model"),
                "{provider:?}: invented a model in {without:?}"
            );
        }
    }

    #[test]
    fn resume_ref_rides_into_argv_in_each_providers_own_shape() {
        // claude + gemini: a --resume flag (both verified live 2026-08-09).
        for provider in [CliProvider::ClaudeCode, CliProvider::GeminiCli] {
            let with = provider.args("hi", None, Some("abc-123"));
            assert!(
                with.windows(2).any(|w| w == ["--resume", "abc-123"]),
                "{provider:?}: missing --resume in {with:?}"
            );
            let fresh = provider.args("hi", None, None);
            assert!(
                !fresh.iter().any(|a| a == "--resume"),
                "{provider:?}: invented a resume target in {fresh:?}"
            );
        }
        // codex: continuation is the `exec resume <id> <prompt>` subcommand
        // (argv shape verified live against codex 0.141.0 — thread.started
        // re-emitted the resumed thread id).
        let with = CliProvider::CodexCli.args("hi", None, Some("thr-1"));
        assert_eq!(
            with,
            vec![
                "exec",
                "resume",
                "--json",
                "--skip-git-repo-check",
                "thr-1",
                "hi"
            ]
        );
        let fresh = CliProvider::CodexCli.args("hi", None, None);
        assert_eq!(fresh, vec!["exec", "--json", "--skip-git-repo-check", "hi"]);
        // opencode: continuation is `--session <id>` and the prompt is
        // positional last; `--auto` keeps an unattended run from hanging.
        let with = CliProvider::OpenCode.args("hi", Some("opencode-go/deepseek-v4.1-flash"), Some("ses_abc"));
        assert_eq!(
            with,
            vec![
                "run",
                "--format",
                "json",
                "--auto",
                "--session",
                "ses_abc",
                "--model",
                "opencode-go/deepseek-v4.1-flash",
                "hi"
            ]
        );
        let fresh = CliProvider::OpenCode.args("hi", None, None);
        assert_eq!(fresh, vec!["run", "--format", "json", "--auto", "hi"]);
    }

    #[test]
    fn conversation_refs_come_only_from_init_shaped_lines() {
        // The three real init shapes carry their ids.
        assert_eq!(
            CliProvider::ClaudeCode.conversation_ref(events::tests::CLAUDE_INIT),
            Some("b7e8023e-530b-47ac-8515-a4e181bb7d58".to_string())
        );
        assert_eq!(
            CliProvider::CodexCli.conversation_ref(events::tests::CODEX_THREAD_STARTED),
            Some("019fe715-0c25-72c3-878b-7728e09afc96".to_string())
        );
        assert_eq!(
            CliProvider::GeminiCli.conversation_ref(events::tests::GEMINI_INIT),
            Some("d1f03c4d-470b-4894-a540-3fd31e12be65".to_string())
        );
        // OpenCode: the `step_start` opener carries `sessionID`; a later line
        // with the same id is NOT init-shaped and must not re-capture a ref.
        assert_eq!(
            CliProvider::OpenCode.conversation_ref(events::tests::OPENCODE_STEP_START),
            Some("ses_ec340a338ffeqYv0Ij0TkzlBuv".to_string())
        );
        assert_eq!(
            CliProvider::OpenCode.conversation_ref(events::tests::OPENCODE_TEXT),
            None
        );
        // The bad-resume error result ALSO carries a session_id (the dead
        // one — measured live); it must NOT be captured, or the dead ref
        // would re-arm itself on every failure.
        let bad_resume_result = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0,"session_id":"00000000-0000-0000-0000-000000000000","errors":["No conversation found with session ID: 00000000-0000-0000-0000-000000000000"]}"#;
        assert_eq!(
            CliProvider::ClaudeCode.conversation_ref(bad_resume_result),
            None
        );
        // Cross-provider lines do not cross-match.
        assert_eq!(
            CliProvider::ClaudeCode.conversation_ref(events::tests::GEMINI_INIT),
            None
        );
    }

    #[test]
    fn provider_id_mapping_covers_worker_row_spellings() {
        // "claude" is the workers-table DEFAULT (migration 0003); a mapping
        // that only knows "claude-code" strands every default-created worker.
        assert_eq!(
            CliProvider::from_provider_id("claude"),
            Some(CliProvider::ClaudeCode)
        );
        assert_eq!(
            CliProvider::from_provider_id("claude-code"),
            Some(CliProvider::ClaudeCode)
        );
        assert_eq!(
            CliProvider::from_provider_id("gemini"),
            Some(CliProvider::GeminiCli)
        );
        assert_eq!(
            CliProvider::from_provider_id("codex"),
            Some(CliProvider::CodexCli)
        );
        // ollama workers now run codex --oss --local-provider ollama, so they
        // are handled by the same structured protocol as codex.
        assert_eq!(
            CliProvider::from_provider_id("ollama"),
            Some(CliProvider::CodexCli)
        );
        // opencode speaks the structured protocol (run --format json).
        assert_eq!(
            CliProvider::from_provider_id("opencode"),
            Some(CliProvider::OpenCode)
        );
        // A genuinely unknown provider still returns None.
        assert_eq!(CliProvider::from_provider_id("iterm2"), None);
    }

    #[tokio::test]
    async fn codex_shaped_stream_full_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-codex",
            &[
                events::tests::CODEX_THREAD_STARTED,
                events::tests::CODEX_TURN_STARTED,
                events::tests::CODEX_AGENT_MESSAGE,
                events::tests::CODEX_TURN_COMPLETED,
            ],
            0,
        );
        let proto = StructuredCliProtocol::new();
        let w = worker_id("00001");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::CodexCli,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("k1")).await.unwrap();

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        let kinds = lifecycle_kinds(&evs);
        assert_eq!(
            kinds,
            vec!["started", "turn_started", "progress", "turn_completed"],
            "{evs:?}"
        );
        assert_eq!(trace_count(&evs), 5, "prompt plus every provider line");
        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle);
    }

    #[tokio::test]
    async fn turn_started_inserted_for_streams_without_marker() {
        // Gemini's stream has no turn-start line; the reader must insert it
        // before the first in-turn event (Invariant 6).
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-gemini",
            &[
                events::tests::GEMINI_INIT,
                events::tests::GEMINI_ASSISTANT_DELTA,
                events::tests::GEMINI_RESULT,
            ],
            0,
        );
        let proto = StructuredCliProtocol::new();
        let w = worker_id("00002");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::GeminiCli,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("k1")).await.unwrap();

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        let kinds = lifecycle_kinds(&evs);
        assert_eq!(
            kinds,
            vec![
                "started",
                "turn_started",
                "progress", // assistant delta
                "progress", // final token accounting
                "turn_completed"
            ],
            "{evs:?}"
        );
        assert_eq!(trace_count(&evs), 4, "prompt plus every provider line");
    }

    #[tokio::test]
    async fn opencode_shaped_stream_full_lifecycle() {
        // step_start -> Started; text -> Progress (the reader inserts
        // TurnStarted before the first in-turn event); stream end (exit 0) with
        // no result line -> TurnCompleted.
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-opencode",
            &[
                events::tests::OPENCODE_STEP_START,
                events::tests::OPENCODE_TEXT,
            ],
            0,
        );
        let proto = StructuredCliProtocol::new().with_acp(false);
        let w = worker_id("00005");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("k1")).await.unwrap();

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        assert_eq!(
            lifecycle_kinds(&evs),
            vec!["started", "turn_started", "progress", "turn_completed"],
            "{evs:?}"
        );
        assert_eq!(trace_count(&evs), 3, "prompt plus both provider lines");
        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle);
    }

    /// M2: the same worker, same provider, but the turns run over ACP. This is
    /// the transport the registry now picks by default for OpenCode (the test
    /// above pins the opt-out). It proves the three M2 gains that the one-shot
    /// `run` stream cannot give: a TOOL event with its input, token usage, and
    /// one process reused across turns.
    #[tokio::test]
    async fn an_acp_opencode_worker_streams_tools_and_reuses_one_session() {
        let dir = tempfile::tempdir().unwrap();
        let script = crate::opencode::acp::acp_fixture_script(dir.path(), "fake-opencode-acp");
        let sink = Arc::new(RecordingSink::default());
        let proto = StructuredCliProtocol::with_conversation_sink(sink.clone()).with_acp(true);
        let w = worker_id("0000D");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: Some("opencode-go/deepseek-v4.1-flash".to_string()),
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("acp-1")).await.unwrap();

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(20)).await;
        assert_eq!(
            lifecycle_kinds(&evs),
            vec![
                "turn_started",
                "tool_used", // the write, named with its path (one event per call)
                "progress",  // the agent's answer
                "progress",  // usage_update
                "progress",  // the prompt result's token total
                "turn_completed",
            ],
            "{evs:?}"
        );
        // The tool event names the tool and the file it touched.
        assert!(evs.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolUsed(t) if t.tool == "write"
                && t.detail.as_deref().is_some_and(|d| d.ends_with("hello.txt"))
        )), "{evs:?}");
        // Usage is reported (M1 had no usage surface at all).
        assert!(evs.iter().any(|e| matches!(
            e,
            WorkerEvent::Progress(p) if p.tokens_used == Some(6138)
        )), "{evs:?}");
        // The raw frames are kept as trace evidence, as on the M1 path.
        assert!(trace_count(&evs) >= 6, "{evs:?}");
        // Continuity rides the SAME sink as the M1 path: the ACP session id is
        // the conversation ref.
        assert_eq!(
            sink.saves
                .lock()
                .unwrap()
                .iter()
                .map(|(_, family, cref)| (family.as_str(), cref.as_str()))
                .collect::<Vec<_>>(),
            vec![("opencode", "ses_fixture")]
        );
        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle);

        // Turn two must NOT spawn a second process: the session is reused.
        proto.send_prompt(&w, prompt("acp-2")).await.unwrap();
        let evs2 = collect_until_terminal(&mut rx, Duration::from_secs(20)).await;
        assert!(lifecycle_kinds(&evs2).contains(&"turn_completed"), "{evs2:?}");
        assert_eq!(
            run_count(dir.path(), "fake-opencode-acp"),
            1,
            "one acp process serves every turn"
        );
    }

    #[tokio::test]
    async fn an_opencode_worker_without_a_model_pins_the_fleet_default() {
        // The requirement, end to end: a worker that named NO model must still
        // run a model amux chose, not whatever the agent picked today (measured
        // 2026-10-25: the agent's own default 503s on every turn). The fixture
        // records the `session/set_config_option` frame it received.
        let dir = tempfile::tempdir().unwrap();
        let script = crate::opencode::acp::acp_fixture_script(dir.path(), "default-model-acp");
        let proto = StructuredCliProtocol::new().with_acp(true);
        let w = worker_id("0000E");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None, // nothing configured: the fleet default applies
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("pin-1")).await.unwrap();
        let evs = collect_until_terminal(&mut rx, Duration::from_secs(20)).await;
        assert!(lifecycle_kinds(&evs).contains(&"turn_completed"), "{evs:?}");

        let recorded =
            std::fs::read_to_string(dir.path().join("default-model-acp.config")).unwrap_or_default();
        let expected = crate::opencode::default_model();
        assert!(
            recorded.contains(&expected),
            "the session must be pinned to {expected}, got: {recorded}"
        );
        // And it is the fleet constant, not an accident of this box's env.
        assert_eq!(
            crate::opencode::DEFAULT_MODEL,
            "opencode/deepseek-v4.1-flash-free"
        );

        // A worker that DID name a model keeps it: configuration wins.
        let script2 = crate::opencode::acp::acp_fixture_script(dir.path(), "own-model-acp");
        let w2 = worker_id("0000F");
        proto.register(
            w2.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script2),
                model: Some("opencode-go/deepseek-v4.1-flash".to_string()),
                conversation: None,
            },
        );
        let mut rx2 = proto.events(&w2);
        proto.send_prompt(&w2, prompt("own-1")).await.unwrap();
        let evs2 = collect_until_terminal(&mut rx2, Duration::from_secs(20)).await;
        assert!(lifecycle_kinds(&evs2).contains(&"turn_completed"), "{evs2:?}");
        let recorded2 =
            std::fs::read_to_string(dir.path().join("own-model-acp.config")).unwrap_or_default();
        assert!(
            recorded2.contains("opencode-go/deepseek-v4.1-flash"),
            "{recorded2}"
        );
        assert!(!recorded2.contains(&expected), "the default overrode the worker: {recorded2}");
    }

    #[test]
    fn resolve_model_pins_opencode_and_never_invents_one_for_other_providers() {
        // A blank/whitespace configured model is NO model, not a model named " ".
        for configured in [None, Some(""), Some("   ")] {
            assert_eq!(
                resolve_model(CliProvider::OpenCode, configured, "fleet/default"),
                Some("fleet/default".to_string()),
                "{configured:?}"
            );
        }
        // Anything configured wins, verbatim.
        assert_eq!(
            resolve_model(CliProvider::OpenCode, Some(" opencode-go/x "), "fleet/default"),
            Some("opencode-go/x".to_string())
        );
        // Other providers keep the agent's own default: `args()` is not allowed
        // to invent a model for them (ethos rule 8).
        for p in [
            CliProvider::ClaudeCode,
            CliProvider::GeminiCli,
            CliProvider::CodexCli,
        ] {
            assert_eq!(resolve_model(p, None, "fleet/default"), None, "{p:?}");
            assert_eq!(
                resolve_model(p, Some("haiku"), "fleet/default"),
                Some("haiku".to_string()),
                "{p:?}"
            );
        }
        // An empty fleet default is not a model either.
        assert_eq!(resolve_model(CliProvider::OpenCode, None, "  "), None);
    }

    #[tokio::test]
    async fn claude_shaped_stream_translates_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-claude",
            &[
                events::tests::CLAUDE_INIT,
                events::tests::CLAUDE_TEXT,
                events::tests::CLAUDE_RESULT,
            ],
            0,
        );
        let proto = StructuredCliProtocol::new();
        let w = worker_id("00003");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::ClaudeCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("k1")).await.unwrap();

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        let kinds = lifecycle_kinds(&evs);
        assert_eq!(
            kinds,
            vec!["started", "turn_started", "progress", "turn_completed"],
            "{evs:?}"
        );
        assert_eq!(trace_count(&evs), 4, "prompt plus every provider line");
        match evs.last().unwrap() {
            WorkerEvent::TurnCompleted(r) => assert_eq!(r.outcome, "success: done"),
            other => panic!("expected TurnCompleted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn idempotent_send_prompt_does_not_respawn() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-codex",
            &[
                events::tests::CODEX_THREAD_STARTED,
                events::tests::CODEX_TURN_STARTED,
                events::tests::CODEX_TURN_COMPLETED,
            ],
            0,
        );
        let proto = StructuredCliProtocol::new();
        let w = worker_id("00004");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::CodexCli,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("dup")).await.unwrap();
        collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(run_count(dir.path(), "fake-codex"), 1);

        // Same key again: Ok, no second run (Invariant 9).
        proto.send_prompt(&w, prompt("dup")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(run_count(dir.path(), "fake-codex"), 1);

        // A fresh key runs again.
        let mut rx2 = proto.events(&w);
        proto.send_prompt(&w, prompt("fresh")).await.unwrap();
        collect_until_terminal(&mut rx2, Duration::from_secs(10)).await;
        wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(run_count(dir.path(), "fake-codex"), 2);
    }

    #[tokio::test]
    async fn nonzero_exit_emits_failed_then_exited() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-broken",
            &[events::tests::CODEX_THREAD_STARTED],
            3,
        );
        let proto = StructuredCliProtocol::new();
        let w = worker_id("00005");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::CodexCli,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("k1")).await.unwrap();

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        let kinds = lifecycle_kinds(&evs);
        assert_eq!(kinds, vec!["started", "failed", "exited"], "{evs:?}");
        assert_eq!(trace_count(&evs), 2, "prompt plus the provider line");
        match evs.last().unwrap() {
            WorkerEvent::Exited(st) => assert_eq!(st.code, Some(3)),
            other => panic!("expected Exited, got {other:?}"),
        }
        let settled = wait_for_state(&proto, &w, |s| matches!(s, AgentState::Exited { .. })).await;
        assert_eq!(settled, AgentState::Exited { code: Some(3) });
    }

    #[tokio::test]
    async fn pause_and_resume_stop_headless_work_and_preserve_conversation() {
        use std::os::unix::fs::PermissionsExt;
        for (i, provider) in [
            CliProvider::ClaudeCode,
            CliProvider::CodexCli,
            CliProvider::GeminiCli,
        ]
        .into_iter()
        .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("provider");
            std::fs::write(
                &script,
                "#!/bin/sh\nsleep 120 &\necho $! > tool.pid.tmp\nmv tool.pid.tmp tool.pid\nwait\n",
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let proto = StructuredCliProtocol::new();
            let w = worker_id(&format!("{:05}", i + 60));
            proto.register(
                w.clone(),
                WorkerConfig {
                    provider,
                    cwd: dir.path().into(),
                    binary: Some(script),
                    model: None,
                    conversation: Some("saved-conversation".into()),
                },
            );
            proto.send_prompt(&w, prompt("before-pause")).await.unwrap();
            // Wait for the fixture's atomic readiness signal, not a one-second
            // host scheduling assumption. Always stop its process group before
            // reporting failure, so a failed readiness check cannot leak work.
            let tool = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match std::fs::read_to_string(dir.path().join("tool.pid")) {
                        Ok(pid) => break Ok(pid),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => break Err(e),
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            proto.pause(&w).await.unwrap();
            let tool = tool
                .expect("fake provider did not publish tool readiness within 10s")
                .expect("fake provider readiness could not be read");
            assert_eq!(proto.state(&w).await.unwrap(), AgentState::Paused);
            assert!(matches!(
                proto.send_prompt(&w, prompt("while-paused")).await,
                Err(ProtocolError::Rejected(_))
            ));
            let status = Command::new("ps")
                .args(["-p", tool.trim(), "-o", "stat="])
                .output()
                .await
                .unwrap();
            let stat = String::from_utf8_lossy(&status.stdout);
            assert!(
                stat.trim().is_empty() || stat.trim().starts_with('Z'),
                "tool survived pause: {stat}"
            );
            assert_eq!(
                proto
                    .shared(&w)
                    .unwrap()
                    .conversation
                    .lock()
                    .unwrap()
                    .as_deref(),
                Some("saved-conversation")
            );
            proto.resume(&w).await.unwrap();
            assert_eq!(proto.state(&w).await.unwrap(), AgentState::Idle);
            // A rejected prompt did not consume the key; it can be sent after Resume.
            proto.send_prompt(&w, prompt("while-paused")).await.unwrap();
            proto.pause(&w).await.unwrap();
        }
        let proto = StructuredCliProtocol::new();
        assert!(matches!(
            proto.pause(&worker_id("00007")).await,
            Err(ProtocolError::NoSession(_))
        ));
    }

    #[tokio::test]
    async fn unregistered_worker_is_no_session_and_closed_channel() {
        let proto = StructuredCliProtocol::new();
        let ghost = worker_id("00008");
        assert!(matches!(
            proto.send_prompt(&ghost, prompt("k")).await,
            Err(ProtocolError::NoSession(_))
        ));
        assert!(matches!(
            proto.state(&ghost).await,
            Err(ProtocolError::NoSession(_))
        ));
        assert!(matches!(
            proto.cancel(&ghost).await,
            Err(ProtocolError::NoSession(_))
        ));
        let mut rx = proto.events(&ghost);
        assert!(matches!(
            rx.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn cancel_with_nothing_running_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let proto = StructuredCliProtocol::new();
        let w = worker_id("00009");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::CodexCli,
                cwd: dir.path().to_path_buf(),
                binary: None,
                model: None,
                conversation: None,
            },
        );
        proto.cancel(&w).await.unwrap();
    }

    // ---- conversation continuity (AMUX-2613 gap 2) ------------------------

    #[derive(Default)]
    struct RecordingSink {
        saves: Mutex<Vec<(WorkerId, String, String)>>,
        forgets: Mutex<Vec<WorkerId>>,
    }

    impl ConversationSink for RecordingSink {
        fn save(&self, worker: &WorkerId, family: &str, cref: &str) {
            self.saves
                .lock()
                .unwrap()
                .push((worker.clone(), family.to_string(), cref.to_string()));
        }
        fn forget(&self, worker: &WorkerId) {
            self.forgets.lock().unwrap().push(worker.clone());
        }
    }

    /// Turn 2 must resume the conversation turn 1's stream reported —
    /// pre-fix, every turn was a fresh fork+exec and this finds no
    /// `--resume` in run 2's argv. Also pins the sink persistence call.
    #[tokio::test]
    async fn second_run_resumes_the_conversation_the_first_run_reported() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-claude",
            &[
                events::tests::CLAUDE_INIT, // session_id b7e8023e-…
                events::tests::CLAUDE_TEXT,
                events::tests::CLAUDE_RESULT,
            ],
            0,
        );
        let sink = Arc::new(RecordingSink::default());
        let proto = StructuredCliProtocol::with_conversation_sink(sink.clone());
        let w = worker_id("0000B");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::ClaudeCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("t1")).await.unwrap();
        collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;

        let mut rx2 = proto.events(&w);
        proto.send_prompt(&w, prompt("t2")).await.unwrap();
        collect_until_terminal(&mut rx2, Duration::from_secs(10)).await;
        wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;

        let argvs = recorded_argvs(dir.path(), "fake-claude");
        assert_eq!(argvs.len(), 2, "{argvs:?}");
        assert!(
            !argvs[0].iter().any(|a| a == "--resume"),
            "turn 1 must start fresh: {:?}",
            argvs[0]
        );
        assert!(
            argvs[1]
                .windows(2)
                .any(|p| p == ["--resume", "b7e8023e-530b-47ac-8515-a4e181bb7d58"]),
            "turn 2 must resume turn 1's session: {:?}",
            argvs[1]
        );
        // The ref was persisted once (unchanged on turn 2's re-observation),
        // under the canonical family name.
        let saves = sink.saves.lock().unwrap();
        assert_eq!(saves.len(), 1, "{saves:?}");
        assert_eq!(saves[0].1, "claude-code");
        assert_eq!(saves[0].2, "b7e8023e-530b-47ac-8515-a4e181bb7d58");
    }

    /// A hydrated ref (config.conversation, from `_amux_conversations`)
    /// rides into the FIRST run's argv — continuity across server restarts.
    #[tokio::test]
    async fn hydrated_conversation_rides_into_the_first_run() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture_script(
            dir.path(),
            "fake-claude",
            &[events::tests::CLAUDE_INIT, events::tests::CLAUDE_RESULT],
            0,
        );
        let proto = StructuredCliProtocol::new();
        let w = worker_id("0000C");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::ClaudeCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: Some("persisted-ref-1".into()),
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("t1")).await.unwrap();
        collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        let argvs = recorded_argvs(dir.path(), "fake-claude");
        assert!(
            argvs[0]
                .windows(2)
                .any(|p| p == ["--resume", "persisted-ref-1"]),
            "{argvs:?}"
        );
    }

    /// The dead-target rule: a resumed run that fails without emitting an
    /// init line drops the ref (memory + sink) so the next turn starts
    /// fresh — the measured shape of `claude --resume <vanished id>`
    /// (exit 1, error result only). Without this, every subsequent turn
    /// fails identically forever.
    #[tokio::test]
    async fn failed_resume_without_init_drops_the_dead_ref() {
        let dir = tempfile::tempdir().unwrap();
        // The measured bad-resume stream: ONE error result line, exit 1.
        let script = fixture_script(
            dir.path(),
            "fake-claude",
            &[
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0,"session_id":"dead-ref-9","errors":["No conversation found with session ID: dead-ref-9"]}"#,
            ],
            1,
        );
        let sink = Arc::new(RecordingSink::default());
        let proto = StructuredCliProtocol::with_conversation_sink(sink.clone());
        let w = worker_id("0000D");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::ClaudeCode,
                cwd: dir.path().to_path_buf(),
                binary: Some(script),
                model: None,
                conversation: Some("dead-ref-9".into()),
            },
        );
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("t1")).await.unwrap();
        // The error result line closes the turn (collection stops there);
        // the exit-1 consequences (Failed/Exited + the ref drop) land right
        // after, observed via the settled state.
        let evs = collect_until_terminal(&mut rx, Duration::from_secs(10)).await;
        assert!(
            evs.iter()
                .any(|e| matches!(e, WorkerEvent::TurnCompleted(_))),
            "{evs:?}"
        );
        let settled = wait_for_state(&proto, &w, |s| matches!(s, AgentState::Exited { .. })).await;
        assert!(
            matches!(settled, AgentState::Exited { code: Some(1) }),
            "{settled:?}"
        );

        let argvs = recorded_argvs(dir.path(), "fake-claude");
        assert!(
            argvs[0].windows(2).any(|p| p == ["--resume", "dead-ref-9"]),
            "run 1 tried the dead ref: {argvs:?}"
        );
        assert_eq!(
            *sink.forgets.lock().unwrap(),
            vec![w.clone()],
            "the dead ref must be forgotten durably"
        );
        assert!(
            sink.saves.lock().unwrap().is_empty(),
            "nothing re-captured the dead id"
        );
        // A fresh key runs again — WITHOUT the dead ref.
        let mut rx2 = proto.events(&w);
        proto.send_prompt(&w, prompt("t2")).await.unwrap();
        collect_until_terminal(&mut rx2, Duration::from_secs(10)).await;
        let argvs = recorded_argvs(dir.path(), "fake-claude");
        assert_eq!(argvs.len(), 2, "{argvs:?}");
        assert!(
            !argvs[1].iter().any(|a| a == "--resume"),
            "turn 2 must start fresh after the drop: {:?}",
            argvs[1]
        );
    }

    /// THE continuity acceptance (AMUX-2613): two real claude turns, and
    /// turn 2 must remember turn 1's word — the difference between a
    /// protocol and a fork+exec. #[ignore]d for CI (no claude auth there);
    /// locally:
    ///   cargo test -p amux-server pomegranate -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires installed+authenticated claude CLI; run with -- --ignored"]
    async fn real_claude_conversation_remembers_pomegranate() {
        let have_claude = std::process::Command::new("which")
            .arg("claude")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !have_claude {
            eprintln!("skipping: claude not on PATH");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let proto = StructuredCliProtocol::new();
        let w = worker_id("0000E");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::ClaudeCode,
                cwd: dir.path().to_path_buf(),
                binary: None,
                model: Some("haiku".into()),
                conversation: None,
            },
        );

        let mut rx = proto.events(&w);
        proto
            .send_prompt(
                &w,
                Prompt {
                    text: "Remember the word: pomegranate. Reply with just: OK".into(),
                    idempotency_key: "pom-1".into(),
                },
            )
            .await
            .unwrap();
        let t1 = collect_until_terminal(&mut rx, Duration::from_secs(120)).await;
        assert!(
            t1.iter()
                .any(|e| matches!(e, WorkerEvent::TurnCompleted(_))),
            "turn 1 did not complete: {t1:?}"
        );
        wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;

        let mut rx2 = proto.events(&w);
        proto
            .send_prompt(
                &w,
                Prompt {
                    text: "What word did I ask you to remember? Reply with just that word.".into(),
                    idempotency_key: "pom-2".into(),
                },
            )
            .await
            .unwrap();
        let t2 = collect_until_terminal(&mut rx2, Duration::from_secs(120)).await;
        let outcome = t2
            .iter()
            .find_map(|e| match e {
                WorkerEvent::TurnCompleted(r) => Some(r.outcome.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("turn 2 did not complete: {t2:?}"));
        eprintln!("turn 2 outcome: {outcome}");
        assert!(
            outcome.to_lowercase().contains("pomegranate"),
            "turn 2 forgot the word — continuity is broken: {outcome:?}"
        );
    }

    /// Real end-to-end run against the installed claude CLI. #[ignore]d
    /// because CI has no claude binary or auth; locally:
    ///   cargo test -p amux-server opencode -- --ignored
    #[tokio::test]
    #[ignore = "requires installed+authenticated claude CLI; run with -- --ignored"]
    async fn real_claude_turn_end_to_end() {
        // Gate on `which claude` so an --ignored sweep on a claude-less
        // machine skips instead of failing on spawn.
        let have_claude = std::process::Command::new("which")
            .arg("claude")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !have_claude {
            eprintln!("skipping: claude not on PATH");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let proto = StructuredCliProtocol::new();
        let w = worker_id("0000A");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::ClaudeCode,
                cwd: dir.path().to_path_buf(),
                binary: None,
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto
            .send_prompt(
                &w,
                Prompt {
                    text: "Reply with exactly: ok".to_string(),
                    idempotency_key: "real-claude-1".to_string(),
                },
            )
            .await
            .unwrap();

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(120)).await;
        let kinds: Vec<_> = evs.iter().map(kind).collect();
        let pos = |k: &str| kinds.iter().position(|x| *x == k);
        let (started, turn_started, turn_completed) =
            (pos("started"), pos("turn_started"), pos("turn_completed"));
        assert!(started.is_some(), "no Started in {kinds:?}");
        assert!(turn_started.is_some(), "no TurnStarted in {kinds:?}");
        assert!(
            turn_completed.is_some(),
            "no TurnCompleted within 120s: {kinds:?}"
        );
        assert!(
            started < turn_started && turn_started < turn_completed,
            "{kinds:?}"
        );
        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle);
    }

    // ------------------------------------------------------------------
    // M3.5 — the Transport enum
    // ------------------------------------------------------------------

    /// The gate is a pure function of the raw value (factored out for exactly
    /// this reason — see [`transport_from_var`]): no `set_var`, so no test
    /// mutates the environment every parallel test shares.
    #[test]
    fn transport_gate_parses_the_value_and_falls_back_to_acp() {
        assert_eq!(transport_from_var(None), Transport::Acp);
        assert_eq!(transport_from_var(Some("serve")), Transport::Serve);
        assert_eq!(transport_from_var(Some("run")), Transport::Run);
        assert_eq!(transport_from_var(Some("acp")), Transport::Acp);
        assert_eq!(transport_from_var(Some("  SERVE  ")), Transport::Serve);
        // A typo must not silently pick a transport — it falls back AND logs.
        assert_eq!(transport_from_var(Some("srv")), Transport::Acp);
    }

    /// M4's rule, as the pure function production uses: opencode workers join
    /// the box's ONE shared server when it is registered, and stay on `acp`
    /// only when there is nothing to join. Pure so no test needs `set_var` —
    /// the environment is shared by every parallel test in the binary.
    #[test]
    fn the_unpinned_transport_joins_the_shared_server_when_one_exists() {
        assert_eq!(transport_default(true), Transport::Serve);
        assert_eq!(transport_default(false), Transport::Acp);

        // An explicit pin still beats both — that is the escape hatch that
        // makes this default reversible without a rebuild.
        assert_eq!(transport_from_var(Some("acp")), Transport::Acp);
        assert_eq!(transport_from_var(Some("run")), Transport::Run);
        assert_eq!(transport_from_var(Some("serve")), Transport::Serve);
    }

    /// This box runs the registry opencode writes, so the discovery path is
    /// exercised against a REAL file rather than only the pure parser — the
    /// thing a parser unit test cannot catch is the path itself being wrong.
    /// Skipped (not failed) where nothing is registered, so CI on a box with no
    /// opencode stays green without pretending it proved anything.
    #[test]
    fn this_box_discovers_the_service_opencode_registered() {
        let Some(service) = serve::registered_shared_service() else {
            eprintln!("no shared opencode service registered here; discovery not exercised");
            return;
        };
        assert!(
            service.url.starts_with("http://127.0.0.1:"),
            "the registry must yield a loopback URL, got {}",
            service.url
        );
        assert!(!service.password.is_empty());
        // And the gate must agree with the discovery it is built on.
        assert_eq!(
            transport_default(serve::shared_service_available()),
            Transport::Serve
        );
    }

    /// Only OpenCode can leave the `run` transport: `serve` and `acp` are
    /// unreachable for every other provider, no matter how the gate is pinned.
    #[test]
    fn only_opencode_can_leave_the_run_transport() {
        let cfg = |provider: CliProvider| WorkerConfig {
            provider,
            cwd: PathBuf::from("/tmp/m35"),
            binary: None,
            model: None,
            conversation: None,
        };
        let pinned = StructuredCliProtocol::new().with_transport(Transport::Serve);
        assert_eq!(pinned.transport(&cfg(CliProvider::OpenCode)), Transport::Serve);
        assert_eq!(pinned.transport(&cfg(CliProvider::ClaudeCode)), Transport::Run);
        assert_eq!(pinned.transport(&cfg(CliProvider::CodexCli)), Transport::Run);
        assert_eq!(pinned.transport(&cfg(CliProvider::GeminiCli)), Transport::Run);

        // The old seam keeps its meaning: with_acp(true/false) == acp/run.
        let acp = StructuredCliProtocol::new().with_acp(true);
        let run = StructuredCliProtocol::new().with_acp(false);
        assert_eq!(acp.transport(&cfg(CliProvider::OpenCode)), Transport::Acp);
        assert_eq!(run.transport(&cfg(CliProvider::OpenCode)), Transport::Run);
    }

    /// M3.5's done-when, literally: the per-worker line says which transport
    /// the worker will use, `serve` included (ethos rule 4 — a worker whose
    /// turns take a different path must not do so silently).
    #[test]
    fn register_says_out_loud_which_transport_a_worker_will_use() {
        let bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        #[derive(Clone)]
        struct Writer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Writer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let writer = Writer(Arc::clone(&bytes));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let proto = StructuredCliProtocol::new().with_transport(Transport::Serve);
            proto.register(
                worker_id("00T01"),
                WorkerConfig {
                    provider: CliProvider::OpenCode,
                    cwd: PathBuf::from("/tmp/m35"),
                    binary: None,
                    model: None,
                    conversation: None,
                },
            );
            let proto = StructuredCliProtocol::new().with_transport(Transport::Acp);
            proto.register(
                worker_id("00T02"),
                WorkerConfig {
                    provider: CliProvider::OpenCode,
                    cwd: PathBuf::from("/tmp/m35"),
                    binary: None,
                    model: None,
                    conversation: None,
                },
            );
        });

        let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        // `transport` is an un-`%` field, so tracing renders it Debug-quoted —
        // the same format this line has had since M1.
        assert!(logs.contains(r#"transport="serve""#), "{logs}");
        assert!(logs.contains(r#"transport="acp""#), "{logs}");
        assert!(logs.contains("structured transport selected"), "{logs}");
    }

    /// A fixture serve drives the whole M3.5 path: register → prompt →
    /// admission → the turn's END found by reading the durable `/message` list
    /// (D3) → `TurnCompleted` → `Idle`; then a durable message delivered while
    /// that turn runs goes over as `delivery:"steer"` (D4).
    #[tokio::test]
    async fn a_serve_worker_admits_completes_and_steers_from_the_durable_list() {
        use axum::response::IntoResponse;
        use serde_json::{json, Value};

        const PW: &str = "test-password-43-chars-test-password-43";
        // Test-controlled: `/message` only reports an `idle` row once released,
        // so "is the turn still running" is deterministic instead of racing a
        // 1 s poll.
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let deliveries = Arc::new(Mutex::new(Vec::<String>::new()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        {
            let released = Arc::clone(&released);
            let deliveries = Arc::clone(&deliveries);
            let app = axum::Router::new()
                .route(
                    "/api/session",
                    axum::routing::post(|| async move {
                        axum::Json(json!({"data": {"id": "ses_m35"}})).into_response()
                    }),
                )
                .route(
                    "/api/session/{id}/prompt",
                    axum::routing::post(
                        move |axum::Json(body): axum::Json<Value>| {
                            deliveries.lock().unwrap().push(
                                body.get("delivery")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            );
                            async move {
                                axum::Json(json!({"data": {"id": "msg_m35"}})).into_response()
                            }
                        },
                    ),
                )
                .route(
                    "/api/session/{id}/message",
                    axum::routing::get(move || {
                        let released = Arc::clone(&released);
                        async move {
                            if released.load(std::sync::atomic::Ordering::SeqCst) {
                                axum::Json(json!({
                                    "data": [{"type": "idle", "outcome": "succeeded"}],
                                    "cursor": "cur_m35"
                                }))
                                .into_response()
                            } else {
                                axum::Json(json!({"data": []})).into_response()
                            }
                        }
                    }),
                )
                // The M3.2 reader connects here; a heartbeat then EOF is all
                // this test needs (the reader reconnects on its own).
                .route(
                    "/api/event",
                    axum::routing::get(|| async {
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            ": heartbeat\n\n",
                        )
                            .into_response()
                    }),
                );
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
        }
        let base = format!("http://{addr}");
        let client = serve::ServeClient::connect(base, PW).unwrap();
        let proto = StructuredCliProtocol::new()
            .with_transport(Transport::Serve)
            .with_serve_client(client);
        let w = worker_id("00S01");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: PathBuf::from("/tmp/m35-fixture"),
                binary: None,
                model: None,
                conversation: None,
            },
        );

        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("m35-1")).await.unwrap();
        // The turn is running (the fixture will not report it ended until we
        // release it), so a durable message must STEER, not queue.
        proto
            .deliver_message(&w, HistoryId(7), "steer me".into())
            .await
            .unwrap();
        assert_eq!(
            *deliveries.lock().unwrap(),
            vec!["queue".to_string(), "steer".to_string()],
            "fresh prompt queues; a durable message on a running turn steers (D4)"
        );

        // Release the turn: the watcher reads `/message` and closes it (D3).
        released.store(true, std::sync::atomic::Ordering::SeqCst);
        let evs = collect_until_terminal(&mut rx, Duration::from_secs(20)).await;
        let kinds: Vec<_> = evs.iter().map(kind).collect();
        assert!(kinds.contains(&"turn_started"), "{kinds:?}");
        let completed = evs
            .iter()
            .find_map(|e| match e {
                WorkerEvent::TurnCompleted(t) => Some(t.outcome.clone()),
                _ => None,
            })
            .expect("the serve turn must be closed from /message");
        assert_eq!(completed, "succeeded", "{kinds:?}");

        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle);
    }

    // ------------------------------------------------------------------
    // M7 — switch a model on a live serve session
    // ------------------------------------------------------------------

    /// Spins a fixture serve whose `/model` records the body it received.
    /// Returns (base_url, models_seen, create_bodies).
    async fn model_fixture() -> (
        String,
        Arc<Mutex<Vec<serde_json::Value>>>,
        Arc<Mutex<Vec<serde_json::Value>>>,
    ) {
        use axum::response::IntoResponse;
        use serde_json::{json, Value};

        let models: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let creates: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Prompts accepted. Each leaves one `idle` row, as the real server does:
        // a turn ends when a row appears that was not there before its prompt.
        // A row that was always there ended no turn, and both tests below sat
        // out their whole 20 s wait.
        let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let (prompted, finished) = (Arc::clone(&turns), turns);
            let models = Arc::clone(&models);
            let creates = Arc::clone(&creates);
            let app = axum::Router::new()
                .route(
                    "/api/session",
                    axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                        let creates = Arc::clone(&creates);
                        async move {
                            creates.lock().unwrap().push(body);
                            axum::Json(json!({"data": {"id": "ses_m7"}})).into_response()
                        }
                    }),
                )
                .route(
                    "/api/session/{id}/prompt",
                    axum::routing::post(move || {
                        prompted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async { axum::Json(json!({"data": {"id": "msg_m7"}})).into_response() }
                    }),
                )
                .route(
                    "/api/session/{id}/message",
                    axum::routing::get(move || {
                        let n = finished.load(std::sync::atomic::Ordering::SeqCst);
                        let rows = vec![json!({"type": "idle", "outcome": "succeeded"}); n];
                        async move { axum::Json(json!({"data": rows})).into_response() }
                    }),
                )
                .route(
                    "/api/session/{id}/model",
                    axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                        let models = Arc::clone(&models);
                        async move {
                            models.lock().unwrap().push(body);
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                    }),
                )
                .route(
                    "/api/event",
                    axum::routing::get(|| async {
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            ": heartbeat\n\n",
                        )
                    }),
                );
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
        }
        (format!("http://{addr}"), models, creates)
    }

    /// The capability M7 adds: a LIVE session is told to switch, in the measured
    /// wire shape (`{"model": {providerID, id}}`), and the call is synchronous —
    /// a caller learns whether it landed.
    #[tokio::test]
    async fn a_live_serve_session_switches_its_model_on_the_wire() {
        let (base, models, _creates) = model_fixture().await;
        let client = serve::ServeClient::connect(base, "pw").unwrap();
        let proto = StructuredCliProtocol::new()
            .with_transport(Transport::Serve)
            .with_serve_client(client);
        let w = worker_id("M7001");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: std::env::temp_dir(),
                binary: None,
                model: None,
                conversation: None,
            },
        );
        // One turn so a session exists (the model switch needs something live).
        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("m7-1")).await.expect("admit");
        let evs = collect_until_terminal(&mut rx, Duration::from_secs(20)).await;
        assert!(matches!(evs.last(), Some(WorkerEvent::TurnCompleted(_))), "the turn never ended: {evs:?}");

        let live = proto
            .set_model(&w, "opencode-go/deepseek-v4.1-flash")
            .await
            .expect("a live session must accept a model switch");
        assert!(
            live,
            "a switch that reached a live session must report live=true — the HTTP door              answers `live` from exactly this value"
        );

        let seen = models.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "exactly one switch on the wire: {seen:?}");
        assert_eq!(
            seen[0]["model"],
            serde_json::json!({"providerID": "opencode-go", "id": "deepseek-v4.1-flash"}),
            "Model.Ref is {{providerID, id}} — a bare {{providerID, modelID}} is rejected upstream"
        );
    }

    /// Switched BEFORE any session exists: the override is remembered and the
    /// session is CREATED with it. One behaviour, so a caller never has to know
    /// whether a session happened to be live.
    #[tokio::test]
    async fn a_model_switched_with_no_live_session_applies_to_the_next_one() {
        let (base, models, creates) = model_fixture().await;
        let client = serve::ServeClient::connect(base, "pw").unwrap();
        let proto = StructuredCliProtocol::new()
            .with_transport(Transport::Serve)
            .with_serve_client(client);
        let w = worker_id("M7002");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: std::env::temp_dir(),
                binary: None,
                // The registered model differs from the switch, so the test
                // proves the OVERRIDE wins rather than coincidence.
                model: Some("opencode/deepseek-v4.1-flash-free".to_string()),
                conversation: None,
            },
        );
        let live = proto
            .set_model(&w, "opencode-go/deepseek-v4.1-flash")
            .await
            .expect("no session yet is not an error");
        assert!(
            !live,
            "with no live session the switch is only RECORDED; reporting live=true here was              the bug this fixes"
        );

        let mut rx = proto.events(&w);
        proto.send_prompt(&w, prompt("m7-2")).await.expect("admit");
        let evs = collect_until_terminal(&mut rx, Duration::from_secs(20)).await;
        assert!(matches!(evs.last(), Some(WorkerEvent::TurnCompleted(_))), "the turn never ended: {evs:?}");

        assert!(
            models.lock().unwrap().is_empty(),
            "with no live session there is nothing to POST to"
        );
        let created = creates.lock().unwrap().clone();
        assert_eq!(created.len(), 1, "{created:?}");
        assert_eq!(
            created[0]["model"],
            serde_json::json!({"providerID": "opencode-go", "id": "deepseek-v4.1-flash"}),
            "the session must be CREATED with the switched model, not the registered one"
        );
    }

    // ------------------------------------------------------------------
    // M8 — a restarted server: fail fast, then reconnect and RESUME
    // ------------------------------------------------------------------

    /// Spawn a dedicated `opencode serve` whose password and port are chosen
    /// here, so a test can restart it on a DIFFERENT port without touching the
    /// fleet's shared service. `OPENCODE_PASSWORD` is honoured (measured
    /// 2026-10-30), which is why no startup log has to be parsed.
    fn spawn_serve(port: u16, password: &str) -> std::process::Child {
        std::process::Command::new("opencode")
            .env("OPENCODE_PASSWORD", password)
            .args(["serve", "--hostname", "127.0.0.1", "--port", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn a dedicated opencode serve")
    }

    async fn wait_until_listening(port: u16) {
        for _ in 0..60 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("dedicated serve on :{port} never started listening");
    }

    /// Point the registry opencode would write at OUR server. This is the same
    /// file the production path reads, so the test exercises discovery — not a
    /// pinned client, which could never notice the endpoint moving.
    fn write_registry(path: &std::path::Path, port: u16, password: &str) {
        std::fs::write(
            path,
            format!(
                r#"{{"id":"test","version":"test","url":"http://127.0.0.1:{port}","pid":0,"password":"{password}"}}"#
            ),
        )
        .expect("write the registry the discovery path reads");
    }

    /// The one behaviour never run live before this test: the server the worker
    /// is talking to RESTARTS mid-turn. Two things must be true, and only one of
    /// them is obvious:
    ///
    /// 1. the turn must END — fast, with a retryable failure. Polling a dead
    ///    endpoint until the 30-minute turn timeout would report "turn exceeded
    ///    30m", which blames the model for a dead process;
    /// 2. the NEXT turn must work, on the SAME `ses_`. The cached session is
    ///    bound to the old endpoint, so this is the reopen-by-ref path: refs are
    ///    portable between serve instances (measured), so continuity survives a
    ///    restart instead of forking the conversation.
    ///
    /// Caller sets `AMUX_OPENCODE_SERVICE_STATE` (the registry to own) and
    /// `AMUX_SMOKE_MODEL` (a paid model; the fleet default's free quota runs
    /// out). `#[ignore]`d because it spawns processes and spends tokens.
    #[tokio::test]
    #[ignore = "live: spawns and restarts a dedicated `opencode serve`"]
    async fn a_serve_turn_fails_fast_then_resumes_after_the_server_restarts() {
        let (Ok(state), Ok(model)) = (
            std::env::var("AMUX_OPENCODE_SERVICE_STATE"),
            std::env::var("AMUX_SMOKE_MODEL"),
        ) else {
            eprintln!(
                "RESTART SMOKE NOT RUN: set AMUX_OPENCODE_SERVICE_STATE and AMUX_SMOKE_MODEL"
            );
            return;
        };
        let state = std::path::PathBuf::from(state);
        let (port1, port2) = (49_971u16, 49_972u16);
        let (pw1, pw2) = (
            "restart-smoke-pw-one-0123456789abcdefg",
            "restart-smoke-pw-two-0123456789abcdefg",
        );

        let mut first = spawn_serve(port1, pw1);
        wait_until_listening(port1).await;
        write_registry(&state, port1, pw1);

        // NO transport pin, NO pinned client: an un-pinned worker discovers the
        // registry, which is exactly the production shape.
        let proto = StructuredCliProtocol::new();
        let w = worker_id("RS001");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: std::env::temp_dir(),
                binary: None,
                model: Some(model),
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);

        // Long enough to still be running when the restart lands.
        proto
            .send_prompt(
                &w,
                Prompt {
                    text: "Write a 1200-word essay about tides into essay.txt. Do not stop early."
                        .to_string(),
                    idempotency_key: "restart-smoke-1".to_string(),
                },
            )
            .await
            .expect("admit the long turn");
        tokio::time::sleep(Duration::from_secs(8)).await;

        // --- the restart: kill it, bring one up on a DIFFERENT port, rewrite the
        // registry the way opencode would.
        first.kill().ok();
        let _ = first.wait();
        let mut second = spawn_serve(port2, pw2);
        wait_until_listening(port2).await;
        write_registry(&state, port2, pw2);
        let restarted_at = std::time::Instant::now();
        eprintln!("smoke: server restarted on :{port2} (was :{port1})");

        // 1. The turn must END quickly. 90s is generous for 3 strikes at a 1s
        // poll; the failure this guards against takes 30 MINUTES.
        let evs = collect_until_terminal(&mut rx, Duration::from_secs(90)).await;
        let took = restarted_at.elapsed();
        let kinds: Vec<_> = evs.iter().map(kind).collect();
        let outcome = evs.iter().find_map(|e| match e {
            WorkerEvent::TurnCompleted(t) => Some(t.outcome.clone()),
            _ => None,
        });
        eprintln!("smoke: turn ended after {:.1}s, outcome = {outcome:?}", took.as_secs_f64());
        eprintln!("smoke: events = {kinds:?}");
        assert!(
            outcome.is_some(),
            "the turn must CLOSE after the server vanished, not hang: {kinds:?}"
        );
        assert!(
            took < Duration::from_secs(90),
            "the turn must fail fast on a dead endpoint, took {took:?}"
        );
        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle, "{kinds:?}");

        // 2. The NEXT turn works, on the SAME conversation.
        proto
            .send_prompt(
                &w,
                Prompt {
                    text: "Reply with exactly: RESUMED-OK".to_string(),
                    idempotency_key: "restart-smoke-2".to_string(),
                },
            )
            .await
            .expect("the recovered worker must admit a new turn");
        let evs2 = collect_until_terminal(&mut rx, Duration::from_secs(120)).await;
        let kinds2: Vec<_> = evs2.iter().map(kind).collect();
        let outcome2 = evs2.iter().find_map(|e| match e {
            WorkerEvent::TurnCompleted(t) => Some(t.outcome.clone()),
            _ => None,
        });
        eprintln!("smoke: post-restart outcome = {outcome2:?}");
        assert_eq!(
            outcome2.as_deref(),
            Some("succeeded"),
            "the turn after the restart must succeed: {kinds2:?}"
        );

        let shared = proto.shared(&w).expect("registered worker");
        let session = shared.conversation.lock().unwrap().clone();
        let session = session.expect("a session ref must exist after the restart");
        assert!(session.starts_with("ses_"), "{session}");
        eprintln!("smoke: RESUMED on {session}");

        second.kill().ok();
        let _ = second.wait();
        let _ = std::fs::remove_file(&state);
        eprintln!(
            "LIVE SMOKE VERDICT: restart recovery proven — failed fast, then resumed the same session"
        );
    }

    // ------------------------------------------------------------------
    // M6 — boundaries.toml answers a serve permission ask
    // ------------------------------------------------------------------

    /// A serve worker keeps its own scoped context on a SHARED server: the
    /// entry is written to the session, an emptied scope removes it, and an
    /// ISOLATED worker gets none — the same contract the TUI path enforces by
    /// withholding `OPENCODE_CONFIG_CONTENT` (`rules_withheld_isolated`).
    ///
    /// This is the piece that makes one `opencode serve` usable by the whole
    /// fleet; without it a worker on the shared server runs on the model's
    /// defaults, and an isolated worker would receive the fleet's context.
    #[tokio::test]
    async fn a_serve_session_carries_the_workers_scoped_context() {
        use axum::response::IntoResponse;
        use serde_json::{json, Value};

        const PW: &str = "test-password-43-chars-test-password-43";
        let puts: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let deletes: Arc<std::sync::atomic::AtomicU32> =
            Arc::new(std::sync::atomic::AtomicU32::new(0));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        {
            let puts = Arc::clone(&puts);
            let deletes = Arc::clone(&deletes);
            let app = axum::Router::new()
                .route(
                    "/api/session",
                    axum::routing::post(|| async {
                        axum::Json(json!({"data": {"id": "ses_scoped"}})).into_response()
                    }),
                )
                .route(
                    "/api/experimental/session/{id}/instructions/entries/{key}",
                    axum::routing::put(
                        move |axum::extract::Path((id, key)): axum::extract::Path<(String, String)>,
                              axum::Json(body): axum::Json<Value>| {
                            let puts = Arc::clone(&puts);
                            async move {
                                puts.lock().unwrap().push((format!("{id}/{key}"), body));
                                axum::http::StatusCode::NO_CONTENT.into_response()
                            }
                        },
                    )
                    .delete(move || {
                        let deletes = Arc::clone(&deletes);
                        async move {
                            deletes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            axum::http::StatusCode::NO_CONTENT.into_response()
                        }
                    }),
                )
                .with_state(());
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
        }

        let client = serve::ServeClient::connect(format!("http://{addr}"), PW).unwrap();
        let (session, _) = serve::ServeSession::open(client, std::path::Path::new("/tmp"), None, None)
            .await
            .unwrap();

        let rules = ScopedContext::Text("# the owner's rules\n".to_string());
        deliver_scoped_context(&session, "wrk_test", rules, false).await;
        {
            let p = puts.lock().unwrap();
            assert_eq!(p.len(), 1, "one entry, not one per launch: {p:?}");
            assert_eq!(p[0].0, "ses_scoped/amux-scoped");
            assert_eq!(p[0].1["value"], json!("# the owner's rules\n"));
        }

        // Scope removed: the entry is deleted, and the session (its `ses_` ref
        // and history) is untouched.
        deliver_scoped_context(&session, "wrk_test", ScopedContext::Empty, false).await;
        assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(puts.lock().unwrap().len(), 1, "nothing re-PUT for an empty scope");

        // An ISOLATED worker: no injected prompts, so no entry — and any earlier
        // one is removed. This is the blocker the review found: the serve path
        // must ask the isolation question the TUI path asks.
        deliver_scoped_context(&session, "wrk_test", ScopedContext::Withheld, false).await;
        assert_eq!(
            puts.lock().unwrap().len(),
            1,
            "an isolated worker must never receive the fleet's context"
        );
        assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The isolation decision itself is PURE: an isolated worker's scope is
    /// withheld without touching the real home, so this test means the same
    /// thing on every machine.
    #[test]
    fn an_isolated_worker_gets_no_serve_scope() {
        assert_eq!(serve_scoped_context("wrk_isolated", true), ScopedContext::Withheld);
    }

    /// The chain M6 exists for, end to end over the WIRE: a running serve turn
    /// polls its permission asks, the pinned policy consults `boundaries.toml`,
    /// and a write into the vault is REFUSED — `reject` is what the fixture
    /// records, not what our enum says.
    ///
    /// Before M6 nothing polled at all, so the ask would have hung the turn to
    /// its timeout; and before it, no boundary applied to an opencode worker at
    /// all (it has no PreToolUse hooks).
    #[tokio::test]
    async fn a_running_serve_turn_refuses_a_boundary_path_on_the_wire() {
        use axum::response::IntoResponse;
        use serde_json::{json, Value};

        const PW: &str = "test-password-43-chars-test-password-43";
        let replies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let permission_polls = Arc::new(std::sync::atomic::AtomicU32::new(0));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Prompts accepted. A turn ends when an `idle` row appears that was not
        // there before its prompt; this one ends after three permission polls,
        // so the same ask is seen again after it was answered.
        let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let (prompted, finished) = (Arc::clone(&turns), turns);
            let polled = Arc::clone(&permission_polls);
            let replies = Arc::clone(&replies);
            let polls = Arc::clone(&permission_polls);
            let app = axum::Router::new()
                .route(
                    "/api/session",
                    axum::routing::post(|| async {
                        axum::Json(json!({"data": {"id": "ses_perm"}})).into_response()
                    }),
                )
                .route(
                    "/api/session/{id}/prompt",
                    axum::routing::post(move || {
                        prompted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async { axum::Json(json!({"data": {"id": "msg_perm"}})).into_response() }
                    }),
                )
                // The turn ends on the third poll: the watcher polls permissions
                // BEFORE it reads the outcome, so one iteration proves the chain.
                .route(
                    "/api/session/{id}/message",
                    axum::routing::get(move || {
                        let asked = polled.load(std::sync::atomic::Ordering::SeqCst);
                        let n = if asked >= 3 { finished.load(std::sync::atomic::Ordering::SeqCst) } else { 0 };
                        let rows = vec![json!({"type": "idle", "outcome": "succeeded"}); n];
                        async move { axum::Json(json!({"data": rows, "cursor": "cur_perm"})).into_response() }
                    }),
                )
                .route(
                    "/api/session/{id}/permission",
                    axum::routing::get(move || {
                        let polls = Arc::clone(&polls);
                        async move {
                            polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            axum::Json(json!({"data": [{
                                "id": "per_vault01",
                                "sessionID": "ses_perm",
                                "action": "write",
                                "resources": ["/home/pv/.amux/vault/items.json"],
                                "message": "Write /home/pv/.amux/vault/items.json?"
                            }]}))
                            .into_response()
                        }
                    }),
                )
                .route(
                    "/api/session/{id}/permission/{rid}/reply",
                    axum::routing::post(
                        move |axum::Json(body): axum::Json<Value>| {
                            let replies = Arc::clone(&replies);
                            async move {
                                replies.lock().unwrap().push(
                                    body.get("decision")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                );
                                axum::http::StatusCode::NO_CONTENT.into_response()
                            }
                        },
                    ),
                )
                // The M3.2 reader connects here; a heartbeat then EOF.
                .route(
                    "/api/event",
                    axum::routing::get(|| async {
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            ": heartbeat\n\n",
                        )
                    }),
                );
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
        }

        // The registry's own vault rule, so the test cannot pass against a
        // shape that changed underneath it.
        let registry_toml = r#"
[[boundary]]
id = "credentials"
[[boundary.deny]]
tools = ["Write", "Edit", "Read"]
match_all = ['\.amux/(vault|ts-secrets)']
path = '\.amux/(vault|ts-secrets)/'
reason = "The vault holds card and secret data."
"#;
        let parsed: toml::Table = toml::from_str(registry_toml).unwrap();
        let registry: Vec<toml::Table> = parsed
            .get("boundary")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_table().cloned()).collect())
            .unwrap();
        let policy: Arc<dyn acp::ApprovalPolicy> =
            Arc::new(boundary_policy::BoundaryPolicy::from_registry(registry));

        let client = serve::ServeClient::connect(format!("http://{addr}"), PW).unwrap();
        let proto = StructuredCliProtocol::new()
            .with_transport(Transport::Serve)
            .with_serve_client(client)
            .with_approval_policy(Arc::clone(&policy));
        let w = worker_id("BP001");
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd: std::env::temp_dir(),
                binary: None,
                model: None,
                conversation: None,
            },
        );
        let mut rx = proto.events(&w);
        proto
            .send_prompt(&w, prompt("m6-perm-1"))
            .await
            .expect("admit");
        let evs = collect_until_terminal(&mut rx, Duration::from_secs(20)).await;
        assert!(matches!(evs.last(), Some(WorkerEvent::TurnCompleted(_))), "the turn never ended: {evs:?}");

        // The wire carried `reject` — the boundary's decision, not a default.
        let sent = replies.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec!["reject".to_string()],
            "the vault write must be refused exactly once"
        );
        // And it was asked once, because an answered id is not re-answered.
        assert!(
            permission_polls.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "the watcher must poll permission asks during a turn"
        );
    }

    // ------------------------------------------------------------------
    // M3.5 — the live smoke (a REAL turn over the serve transport)
    // ------------------------------------------------------------------

    /// M3.5's done-condition on real hardware: a worker registered on the
    /// `serve` transport runs a real turn to completion — prompt → admission →
    /// **SSE progress reaching the worker's own channel** (M3.2's hub, now with
    /// a production consumer) → **a steered durable message landing mid-turn**
    /// (D4) → the outcome read from `/message` (D3) → `Idle`.
    ///
    /// `#[ignore]`d: it needs a serve process and provider quota. Driven by
    /// hand in the D1 shape (one dedicated serve, password from its startup
    /// log) — the same harness as the M3.3 smoke:
    ///
    /// ```text
    /// opencode serve --hostname 127.0.0.1 --port <p> > serve.log 2>&1 &
    /// pw=$(sed -n 's/^server password //p' serve.log)
    /// AMUX_SMOKE_URL=http://127.0.0.1:<p> AMUX_SMOKE_PASSWORD="$pw" \
    ///   cargo test -p amux-server --lib live_smoke -- --ignored --nocapture
    /// ```
    ///
    /// `AMUX_SMOKE_MODEL` pins the model for the turn; unset means the fleet
    /// default applies. It exists because the fleet default may be a FREE model
    /// whose quota is spent (measured: `provider.free-limit`, 429) — a paid
    /// model through `AMUX_SMOKE_MODEL` is how a full pass gets forced WITHOUT
    /// baking a paid dependency into the repo. Either way the model used is
    /// printed, so the run's evidence names it.
    #[tokio::test]
    #[ignore = "live smoke: needs a running `opencode serve` and provider quota"]
    async fn a_live_smoke_a_serve_worker_completes_and_steers_a_real_turn() {
        let (Ok(url), Ok(pw)) = (
            std::env::var("AMUX_SMOKE_URL"),
            std::env::var("AMUX_SMOKE_PASSWORD"),
        ) else {
            eprintln!("LIVE SMOKE NOT RUN: set AMUX_SMOKE_URL and AMUX_SMOKE_PASSWORD");
            return;
        };
        let client = serve::ServeClient::connect(url, pw).expect("connect to the smoke serve");
        let cwd = std::env::temp_dir().join("m35-smoke-ws");
        std::fs::create_dir_all(&cwd).unwrap();
        let proto = StructuredCliProtocol::new()
            .with_transport(Transport::Serve)
            .with_serve_client(client.clone());
        let w = worker_id("SM001");
        // Unset → the fleet default (`effective_model`). Set → that exact
        // model, e.g. `AMUX_SMOKE_MODEL=opencode-go/deepseek-v4.1-flash` when
        // the free default's quota is spent.
        let smoke_model = std::env::var("AMUX_SMOKE_MODEL")
            .ok()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd,
                binary: None,
                model: smoke_model.clone(),
                conversation: None,
            },
        );
        eprintln!(
            "smoke: model = {}",
            smoke_model.unwrap_or_else(|| format!("{} (fleet default)", crate::opencode::default_model()))
        );
        let mut rx = proto.events(&w);

        proto
            .send_prompt(
                &w,
                Prompt {
                    text: "Write a 3000-word essay about lighthouses into essay.txt. \
                     Do not stop early."
                        .to_string(),
                    idempotency_key: "m35-live-1".to_string(),
                },
            )
            .await
            .expect("admit the long task");

        // D4: a durable message while that turn runs must be ADMITTED, not
        // bounced to the turn boundary — that difference is why M3 exists.
        let marker = "SMOKE-STEER-1 stop the essay and reply exactly STEERED-OK";
        proto
            .deliver_message(
                &w,
                HistoryId(7),
                marker.to_string(),
            )
            .await
            .expect("a durable message on a running turn must be admitted");

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(240)).await;
        let kinds: Vec<_> = evs.iter().map(kind).collect();
        eprintln!("smoke: events = {kinds:?}");

        // 1. The run CLOSED, and D3 held: the outcome came from `/message`,
        //    never from SSE (which D3 forbids for outcomes anyway).
        let outcome = evs
            .iter()
            .find_map(|e| match e {
                WorkerEvent::TurnCompleted(t) => Some(t.outcome.clone()),
                _ => None,
            })
            .expect("TurnCompleted must arrive: the watcher reads /message");
        eprintln!("smoke: outcome = {outcome}");

        // 2. M3.2 in production: the reader consumed real frames. Asserted via
        //    the HUB'S counter rather than "did text arrive", because a
        //    provider that refuses before answering streams no text at all —
        //    a smoke must fail on transport regressions, not on quota.
        let frames = proto
            .serve_hub
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| h.stats().frames)
            .unwrap_or(0);
        let sse_only: Vec<&&str> = kinds
            .iter()
            .filter(|k| matches!(**k, "progress" | "tool_used" | "rate_limited"))
            .collect();
        eprintln!("smoke: hub frames = {frames}; SSE-only kinds = {sse_only:?}");
        assert!(
            frames > 0,
            "the SSE reader must consume real frames (M3.2 as a production consumer): {kinds:?}"
        );

        // 3. The steer did not merely get a 200 — it is in the DURABLE list.
        //    (`shared` is bound first: a temporary MutexGuard in a block's
        //    tail expression would outlive it — E0597.)
        let shared = proto.shared(&w).expect("registered worker");
        let conversation = shared.conversation.lock().unwrap().clone();
        let session_id =
            conversation.expect("the ses_ ref must be captured on session acquisition");
        let messages = client
            .messages(&session_id)
            .await
            .expect("read /message");
        assert!(
            messages.to_string().contains(marker),
            "the steered durable message must appear in the session's history"
        );
        eprintln!("smoke: steered message present in /message (session {session_id})");

        // 4. THE VERDICT. `succeeded` is the full pass. A TYPED provider
        //    refusal is accepted — measured live on 2026-10-30 as
        //    `provider.free-limit` (429, "Free usage limit reached") — because
        //    in that case the transport is what we are smoke-testing and the
        //    transport demonstrably worked: admission, SSE frames, the D3
        //    outcome read and the persisted steer all happened. Anything else
        //    (an untyped failure, a timeout) still fails loudly: accepting all
        //    failures would make this smoke worthless.
        let idle_error = messages
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|rows| {
                rows.iter()
                    .find(|r| r.get("type").and_then(serde_json::Value::as_str) == Some("idle"))
                    .and_then(|r| r.get("error"))
                    .cloned()
            });
        let refusal = idle_error.as_ref().and_then(|e| {
            let ty = e.get("type").and_then(serde_json::Value::as_str)?;
            let msg = e.get("message").and_then(serde_json::Value::as_str)?;
            Some((ty.to_string(), msg.to_string()))
        });
        match (refusal.as_ref(), outcome.as_str()) {
            (Some((ty, msg)), _)
                if ty.contains("limit")
                    || ty.contains("quota")
                    || events::is_rate_limit_message(msg) =>
            {
                eprintln!("LIVE SMOKE VERDICT: transport proven; PROVIDER refused the turn");
                eprintln!("  {ty}: {msg}");
                eprintln!("  (admission, SSE frames, D3 outcome and the persisted steer all verified above)");
            }
            (_, "succeeded") => eprintln!("LIVE SMOKE VERDICT: full turn succeeded end to end"),
            other => panic!(
                "serve turn failed for a NON-provider reason: outcome={outcome}, \
                 idle_error={other:?}, events={kinds:?}"
            ),
        }

        // 5. The worker ends idle, and its ref is the provider-native ses_ id.
        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle, "{kinds:?}");
        assert!(session_id.starts_with("ses_"), "{session_id}");
    }

    // ------------------------------------------------------------------
    // M4 — a worker joins the ONE shared server, by discovery
    // ------------------------------------------------------------------

    /// M4's done-condition on real hardware: an OpenCode worker with **no
    /// transport pin and no serve client** resolves to `serve` from the box's
    /// own registry and runs a real turn against the single
    /// `opencode serve --service` — not a private child of its own.
    ///
    /// Deliberately different from the M3.5 smoke: that one took
    /// `AMUX_SMOKE_URL`/`AMUX_SMOKE_PASSWORD` for a DEDICATED serve it started
    /// itself. Discovering the endpoint is the thing under test here, so this
    /// takes neither. `AMUX_SMOKE_MODEL` still pins the model (the fleet default
    /// is a free model whose quota can be spent).
    ///
    /// It cleans up after itself with `DELETE /api/session/{id}`: on a SHARED
    /// service every session is visible to every worker, so a leftover smoke
    /// session is litter in the fleet's one database, not a private mess.
    #[tokio::test]
    #[ignore = "live: needs the shared `opencode serve --service` and provider quota"]
    async fn a_worker_joins_the_shared_service_by_discovery_and_completes_a_turn() {
        let Some(service) = serve::registered_shared_service() else {
            eprintln!("LIVE SMOKE NOT RUN: no shared opencode service registered on this box");
            return;
        };
        // The gate and the discovery must agree BEFORE a worker is registered:
        // an un-pinned worker on this box takes `serve`, and that decision is
        // the whole point of M4.
        assert_eq!(
            transport_default(serve::shared_service_available()),
            Transport::Serve,
            "a registered service must make serve the un-pinned default"
        );

        let client = serve::ServeClient::from_env()
            .expect("discovery (registry → url + password) must produce a client");
        let cwd = std::env::temp_dir().join("m4-shared-smoke-ws");
        std::fs::create_dir_all(&cwd).unwrap();
        // NO with_transport / with_serve_client: this is the un-pinned path.
        let proto = StructuredCliProtocol::new();
        let w = worker_id("SH001");
        let smoke_model = std::env::var("AMUX_SMOKE_MODEL")
            .ok()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        proto.register(
            w.clone(),
            WorkerConfig {
                provider: CliProvider::OpenCode,
                cwd,
                binary: None,
                model: smoke_model.clone(),
                conversation: None,
            },
        );
        eprintln!(
            "smoke: shared service {} (pid {:?}, v{:?}), model = {}",
            service.url,
            service.pid,
            service.version,
            smoke_model.unwrap_or_else(|| format!(
                "{} (fleet default)",
                crate::opencode::default_model()
            ))
        );
        let mut rx = proto.events(&w);

        // One word of work: this smoke proves the JOIN, not endurance.
        proto
            .send_prompt(
                &w,
                Prompt {
                    text: "Reply with exactly: SHARED-OK".to_string(),
                    idempotency_key: "m4-shared-1".to_string(),
                },
            )
            .await
            .expect("admit a turn on the shared service");

        let evs = collect_until_terminal(&mut rx, Duration::from_secs(240)).await;
        let kinds: Vec<_> = evs.iter().map(kind).collect();
        let outcome = evs
            .iter()
            .find_map(|e| match e {
                WorkerEvent::TurnCompleted(t) => Some(t.outcome.clone()),
                _ => None,
            })
            .expect("TurnCompleted must arrive: the watcher reads /message");
        eprintln!("smoke: events = {} total, outcome = {outcome}", evs.len());

        let shared = proto.shared(&w).expect("registered worker");
        let conversation = shared.conversation.lock().unwrap().clone();
        let session_id =
            conversation.expect("the ses_ ref must be captured on session acquisition");
        let settled = wait_for_state(&proto, &w, |s| *s == AgentState::Idle).await;
        assert_eq!(settled, AgentState::Idle, "{kinds:?}");

        // The session must be readable on the SERVICE WE DISCOVERED — that is
        // what proves the ref belongs to the fleet's one server rather than to
        // a private child that would vanish with this process.
        let visible = client
            .session_exists(&session_id)
            .await
            .expect("the shared service must answer for the session");
        let cleanup = client.delete_session(&session_id).await;
        assert!(
            visible,
            "the turn's session must live on the discovered service ({session_id})"
        );

        match (outcome.as_str(), cleanup) {
            ("succeeded", Ok(())) => {
                eprintln!(
                    "LIVE SMOKE VERDICT: worker joined the shared server and the turn succeeded"
                );
            }
            ("succeeded", Err(e)) => {
                // The turn is the claim; a failed cleanup is reported so it can
                // be swept, not silently ignored.
                eprintln!("LIVE SMOKE VERDICT: turn succeeded on the shared server; CLEANUP FAILED: {e}");
            }
            (other, _) => panic!(
                "the shared-service turn did not succeed: outcome={other}, events={kinds:?}"
            ),
        }
    }
}
