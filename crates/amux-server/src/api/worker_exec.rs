//! Execution adapters: how a worker TYPE runs, behind one seam (ACW-1/3/6).
//!
//! Every worker is the same durable entity: one env file (or `_amux_workers`
//! row), one board identity, one message ledger, one event stream. What
//! differs by `worker_type` is only how a turn executes and how its output is
//! rendered. The lifecycle code (`start_session`, `stop_for_pause`,
//! `stop_session_process`, `send_text_inner_bound`, `is_running`, `peek_verb`
//! and the fleet list) asks the worker's adapter first and only runs the
//! terminal pipeline when the adapter answers [`Dispatch::Terminal`].
//!
//! The coding adapter answers `Terminal` everywhere: it IS the existing
//! tmux/herdr pipeline, unchanged. The chat adapter handles every operation
//! itself (headless provider turns). A new type implements
//! [`ExecutionAdapter`], adds itself to [`ADAPTERS`] and registers a
//! descriptor in `amux_core::worker_type::REGISTRY`; nothing in the lifecycle
//! code changes.
//!
//! Log signal (two-fix rule): every handled dispatch emits
//! `verdict="worker_exec_dispatch"` with the type and operation, so a sweep
//! can count which adapter served what and spot a chat worker that fell into
//! the terminal pipeline (it would show a tmux `not running` with no dispatch
//! line beside it).

use super::session_verbs::{parse_env, SendOrigin};
use super::AppState;
use amux_core::worker_type::{WorkerTypeId, REGISTRY};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

/// An adapter's answer: it handled the operation, or the worker runs on the
/// shared terminal pipeline and the caller should continue with it.
pub(crate) enum Dispatch<T> {
    Handled(T),
    Terminal,
}

#[async_trait::async_trait]
pub(crate) trait ExecutionAdapter: Send + Sync {
    /// The `amux_core::worker_type` id this adapter executes.
    fn worker_type(&self) -> &'static str;
    /// Bring the worker to a state where it accepts turns.
    async fn start(&self, state: &AppState, name: &str) -> Dispatch<(bool, String)>;
    /// Stop in-flight work. No state: delete/archive call this from paths
    /// that have none, and stopping must not depend on the DB being up.
    async fn stop(&self, name: &str) -> Dispatch<(bool, String)>;
    /// Deliver one message (owner send, peer message, steering, schedule,
    /// board dispatch: all of them converge here).
    async fn deliver(
        &self,
        state: &AppState,
        name: &str,
        text: &str,
        origin: SendOrigin,
    ) -> Dispatch<(bool, String)>;
    /// Liveness for the fleet list and every `is_running` gate.
    fn running(&self, name: &str) -> Dispatch<bool>;
    /// The `/peek` payload, same keys as the terminal shape.
    async fn peek(&self, state: &AppState, name: &str, lines: i64) -> Dispatch<Value>;
    /// Stop the in-flight turn but keep the worker and its queue (the
    /// Escape key of a terminal worker). Terminal workers take real keys.
    async fn interrupt(&self, _name: &str) -> Dispatch<(bool, String)> {
        Dispatch::Terminal
    }
}

/// Both types own a normal terminal. The shell has no agent inside it.
struct TerminalAdapter(&'static str);

pub(crate) fn is_shell(name: &str) -> bool {
    worker_type_of(name).as_str() == WorkerTypeId::SHELL
}

pub(crate) const SHELL_INPUT: &str = "Open this shell in the Terminal tab to type into it directly";

/// Who may open a plain shell: a host shell outside every worker's sandbox.
/// The server decides from what it verified about the caller, never from a
/// header the caller chose to send. Before this, `POST /api/terminal/create`
/// and a shell-type `POST /api/sessions` refused only a request carrying
/// `X-Amux-Session`, so a worker that left its name off got `spawn_pty`
/// (mixpeek-security, 2026-12-27, from 5b9d83af1). Now:
///
/// - any worker mark (session, worker or worker-token header) is refused;
/// - with none, the owner proof decides (`human_proof::check`): the owner
///   passes, a verified member or policy does not, and an unproven request is
///   refused wherever the host has an owner credential. A host with no owner
///   credential has nothing to check against and stays open, as at every
///   other human_proof gate.
///
/// Refusals log `verdict=plain_shell_refused` with the gate and the reason.
pub(crate) fn plain_shell_refusal(headers: &axum::http::HeaderMap, gate: &'static str) -> Option<Response> {
    use super::human_proof::{check, refusal, Proven, Verdict};
    use axum::http::StatusCode;
    let worker_mark = ["x-amux-session", "x-amux-worker", "x-amux-worker-token"].iter().any(|k| {
        headers.get(*k).and_then(|v| v.to_str().ok()).is_some_and(|v| !v.trim().is_empty())
    });
    let deny = |why: &'static str| {
        tracing::warn!(gate, why, "plain shell refused (verdict=plain_shell_refused)");
        (StatusCode::FORBIDDEN, Json(json!({
            "ok": false,
            "code": "plain_shell_owner_only",
            "gate": gate,
            "error": "A plain shell opens only from the owner's dashboard",
            "why": why,
        }))).into_response()
    };
    if worker_mark {
        return Some(deny("the caller is a worker"));
    }
    match check(headers, gate) {
        Verdict::Proven(Proven::Owner) | Verdict::Unproven => None,
        Verdict::Proven(_) => Some(deny("a member or policy may not open a host shell")),
        Verdict::Refused => {
            tracing::warn!(gate, "plain shell refused: no owner proof (verdict=plain_shell_refused)");
            Some(refusal(gate))
        }
    }
}

#[async_trait::async_trait]
impl ExecutionAdapter for TerminalAdapter {
    fn worker_type(&self) -> &'static str {
        self.0
    }
    async fn start(&self, _: &AppState, _: &str) -> Dispatch<(bool, String)> {
        Dispatch::Terminal
    }
    async fn stop(&self, name: &str) -> Dispatch<(bool, String)> {
        if self.0 != WorkerTypeId::SHELL {
            return Dispatch::Terminal;
        }
        // Never type an agent's /exit command into the user's shell.
        super::session_verbs::chat_terminal_kill(name).await;
        Dispatch::Handled(match super::session_verbs::chat_terminal_alive(name).await {
            Some(false) => (true, "stopped".into()),
            _ => (false, "Could not confirm that the shell closed".into()),
        })
    }
    async fn deliver(&self, _: &AppState, _: &str, _: &str, _: SendOrigin) -> Dispatch<(bool, String)> {
        if self.0 == WorkerTypeId::SHELL {
            // Includes schedules, steering and board dispatch, even on a restored queue.
            return Dispatch::Handled((false, SHELL_INPUT.into()));
        }
        Dispatch::Terminal
    }
    fn running(&self, _: &str) -> Dispatch<bool> {
        Dispatch::Terminal
    }
    async fn peek(&self, _: &AppState, _: &str, _: i64) -> Dispatch<Value> {
        Dispatch::Terminal
    }
}

static TERMINAL: TerminalAdapter = TerminalAdapter(WorkerTypeId::CODING);
static SHELL: TerminalAdapter = TerminalAdapter(WorkerTypeId::SHELL);
static CHAT: super::chat_worker::ChatAdapter = super::chat_worker::ChatAdapter;

/// One adapter per registered worker type. `ADAPTERS[0]` serves any id
/// without an adapter, which `WorkerTypeId::descriptor` already maps to
/// coding behaviour.
static ADAPTERS: &[&dyn ExecutionAdapter] = &[&TERMINAL, &CHAT, &SHELL];

pub(crate) fn adapter_for(worker_type: &WorkerTypeId) -> &'static dyn ExecutionAdapter {
    let id = worker_type.descriptor().id;
    ADAPTERS
        .iter()
        .copied()
        .find(|a| a.worker_type() == id)
        .unwrap_or(ADAPTERS[0])
}

/// The type recorded in an env map (`CC_WORKER_TYPE`; absent = coding).
pub(crate) fn worker_type_of_env(value: Option<&str>) -> WorkerTypeId {
    WorkerTypeId::parse(value.unwrap_or("")).unwrap_or_default()
}

pub(crate) fn worker_type_of(name: &str) -> WorkerTypeId {
    worker_type_of_env(parse_env(name).get("CC_WORKER_TYPE"))
}

pub(crate) fn adapter_for_session(name: &str) -> &'static dyn ExecutionAdapter {
    adapter_for(&worker_type_of(name))
}

/// Count a handled dispatch (see module doc).
pub(crate) fn note_dispatch(name: &str, op: &'static str, worker_type: &str) {
    tracing::debug!(
        session = %name, op, worker_type, measured = true, n_considered = 1,
        verdict = "worker_exec_dispatch",
        "worker operation served by its type's execution adapter"
    );
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/worker-types", get(list_types))
        .route("/api/sessions/{name}/chat", get(super::chat_worker::history_route))
        .route(
            "/api/sessions/{name}/chat/stream",
            get(super::chat_worker::stream_route),
        )
        .route(
            "/api/sessions/{name}/chat/interrupt",
            post(super::chat_worker::interrupt_route),
        )
        .route("/api/sessions/{name}/chat/warm", post(super::chat_worker::warm_route))
        .route(
            "/api/sessions/{name}/chat/terminal",
            post(super::chat_worker::terminal_route),
        )
        // Sidecars: named terminals beside a worker that receive nothing (api/sidecars.rs).
        .route("/api/sessions/{name}/sidecars", get(super::sidecars::list).post(super::sidecars::create))
        .route("/api/sessions/{name}/sidecars/{id}", axum::routing::patch(super::sidecars::rename).delete(super::sidecars::delete))
        .route("/api/sessions/{name}/sidecars/{id}/stop", post(super::sidecars::stop))
        .route("/api/sessions/{name}/sidecars/{id}/start", post(super::sidecars::start))
        .route("/api/sessions/{name}/sidecars/{id}/peek", get(super::sidecars::peek))
        .route("/api/sessions/{name}/sidecars/{id}/send", post(super::sidecars::send))
        .route("/api/sessions/{name}/sidecars/{id}/keys", post(super::sidecars::keys))
}

/// The registry, so the create/edit UI renders options and requirements from
/// data rather than from a hardcoded list.
async fn list_types() -> Response {
    Json(json!({
        "default": WorkerTypeId::CODING,
        "types": REGISTRY,
    }))
    .into_response()
}

#[cfg(test)]
mod plain_shell_tests {
    use super::plain_shell_refusal;
    use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};
    use axum::http::{HeaderMap, HeaderValue};

    fn hdr(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn only_the_proven_owner_opens_a_plain_shell() {
        let _g = test_override::set(Mode::Enforce, true);
        assert!(plain_shell_refusal(&hdr(&[(OWNER_PROOF_HEADER, "1")]), "t").is_none(), "the owner opens it");
        assert!(plain_shell_refusal(&hdr(&[]), "t").is_some(), "no header is not the owner");
        for k in ["x-amux-session", "x-amux-worker", "x-amux-worker-token"] {
            assert!(plain_shell_refusal(&hdr(&[(k, "w"), (OWNER_PROOF_HEADER, "1")]), "t").is_some(),
                "a worker mark refuses even beside an owner proof: {k}");
        }
    }

    #[test]
    fn a_host_with_no_owner_credential_stays_open() {
        let _g = test_override::set(Mode::Enforce, false);
        assert!(plain_shell_refusal(&hdr(&[]), "t").is_none());
        assert!(plain_shell_refusal(&hdr(&[("x-amux-session", "w")]), "t").is_some(), "a worker is still refused");
    }
}
