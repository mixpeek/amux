//! Org API (SPA long-tail port): `/api/org*` over the LIVE `org` /
//! `org_members` / `org_invites` tables, route- and field-compatible with
//! the Python handlers — the cloud gateway consumes these shapes.
//!
//! Parity decisions, recorded so they are not "fixed" later:
//! - `GET /api/org` LAZILY CREATES the singleton `('default', 'My
//!   Workspace')` row, exactly like Python's `_get_org()` — the org exists
//!   the first time anyone asks about it.
//! - Invite URLs are built from the REQUEST's `Host` header +
//!   `X-Forwarded-Proto` (https only when the gateway says https, http
//!   otherwise, default host `localhost:<canonical port>`) — Python's shape
//!   `f"{scheme}://{host}/invite/{token}"`, with the fallback host derived
//!   from this server's own port instead of Python's 8822 literal.
//! - Tokens are `secrets.token_urlsafe(24)`-shaped (24 CSPRNG bytes,
//!   base64url, no padding — 32 chars); invites expire in 7 days; the
//!   invites list hides used AND expired rows.
//! - DELETE member/invite answer `{"ok": true}` without existence checks
//!   (Python does not 404 there).
//! - `/invite/{token}` is the public landing + accept flow. Acceptance mints
//!   an HttpOnly member cookie backed by the USED invite row; deleting the
//!   member therefore revokes every later request without another session
//!   table or auth primitive.

use super::calendar::query_rows_json;
use super::AppState;
use crate::db::{PendingEvent, WriteOutcome};
use crate::integrations::email::{base64url_decode, base64url_nopad};
use amux_core::revision::{EntityType, MutationKind};
use axum::extract::{Form, Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub(crate) const MEMBER_COOKIE: &str = "amux_member";
const VERIFIED_MEMBER_HEADER: &str = "x-amux-local-member-verified";
pub(crate) const MEMBER_SCOPE_LEVEL_HEADER: &str = "x-amux-local-member-scope-level";
pub(crate) const MEMBER_SCOPE_NAME_HEADER: &str = "x-amux-local-member-scope-name";
const MEMBER_ACTOR_HEADER: &str = "x-amux-local-member-actor";
const MEMBER_TEAM_ID_HEADER: &str = "x-amux-local-member-team-id";
const MEMBER_TEAM_NAME_B64_HEADER: &str = "x-amux-local-member-team-name-b64";
/// A verified member whose stored role is `admin` (and whose scope is global):
/// set only by [`local_member_identity`] from the database, stripped from every
/// inbound request with the other markers. The owner, 2026-10-26: the people he
/// invites to run a server with him must manage its vault without signing in
/// as the anonymous host owner.
const MEMBER_ADMIN_HEADER: &str = "x-amux-local-member-admin";
/// A verified member whose stored role is `auditor` (governance PR 19): reads
/// the record (ledger, traces, approvals, at-rest report, audit export) and can
/// change nothing. Set only by [`local_member_identity`]; stripped inbound.
const MEMBER_AUDITOR_HEADER: &str = "x-amux-local-member-auditor";
/// The member's session has proved a second factor (governance PR 20,
/// mfa.rs): set only by [`local_member_identity`] from `org_invites.mfa_at`
/// (or an SSO sign-in whose `amr` said so); stripped inbound.
const MEMBER_SESSION_MFA_HEADER: &str = "x-amux-local-member-session-mfa";
/// Names an automated owner-configured policy (the needs-input auto-approver)
/// as the actor of an INTERNAL call. Stripped from inbound requests below with
/// the member markers, so only server code can produce it. Before it existed
/// the policy's board writes carried no header and logged as `api-anonymous`,
/// the same name an owner's dashboard click gets on a box with no auth token:
/// 87 of 201 needsyou exits on GS-12 cards could not say whether the owner or the
/// policy decided (MG-2029, a customer price change, was the policy).
const POLICY_ACTOR_HEADER: &str = "x-amux-internal-policy-actor";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(get_org).patch(patch_org))
        .route("/members", get(list_members))
        .route(
            "/members/{id}",
            axum::routing::patch(patch_member).delete(delete_member),
        )
        .route("/teams", get(list_teams).post(create_team))
        .route(
            "/teams/{id}",
            axum::routing::patch(patch_team).delete(delete_team),
        )
        .route("/invites", get(list_invites).post(create_invite))
        .route("/invites/{token}", axum::routing::delete(delete_invite))
        .merge(super::org_sessions::routes())
        .nest("/people", super::org_people::routes())
        .route_layer(axum::middleware::from_fn(owner_administers))
}

/// Organization administration is the owner's (Mythos 12-20 F2). On a host whose
/// sign-in door holds the only credential (`AMUX_AUTH_TOKEN=none`), a worker's
/// headerless loopback POST to /invites minted a global invite with host access,
/// redeemable by an outsider at the public door, and a DELETE removed real
/// members. Members were already refused here (member_scope_refusal); this
/// refuses a worker, and a caller with no owner proof once one exists. Every
/// change needs the owner, and so does the invite list, which carries tokens.
async fn owner_administers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let read = matches!(*req.method(), Method::GET | Method::HEAD);
    let invites = ["/invites", "/sessions"].iter().any(|p| req.uri().path().contains(p));
    if (!read || invites) && !super::standing_approvals::is_owner_request(req.headers()) {
        tracing::warn!(path = req.uri().path(), method = %req.method(), measured = true, n_considered = 1,
            verdict = "org_admin_refused", "organization administration asked for by a caller that is not the owner");
        return err(StatusCode::FORBIDDEN, json!({
            "error": "organization administration is the owner's",
            "code": "owner_only",
        }));
    }
    next.run(req).await
}

/// Public invite acceptance is mounted outside `require_bearer`.
pub fn public_routes() -> Router<AppState> {
    Router::new().route("/invite/{token}", get(invite_page).post(accept_invite))
}

/// True only for the internal marker inserted by [`local_member_identity`].
/// The middleware removes an inbound copy before doing its database lookup, so
/// this cannot be asserted by a Tailscale/LAN client itself.
pub(crate) fn is_verified_local_member(headers: &HeaderMap) -> bool {
    headers
        .get(VERIFIED_MEMBER_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some("1")
}

/// Server-verified author for an invited human. The marker and value are both
/// removed from inbound requests below, so a member cannot impersonate a
/// worker (or another member) by supplying the ordinary attribution headers.
pub(crate) fn local_member_actor(headers: &HeaderMap) -> Option<&str> {
    if !is_verified_local_member(headers) {
        return None;
    }
    headers
        .get(MEMBER_ACTOR_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The automated policy that made this internal call, if one did.
pub(crate) fn policy_actor(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(POLICY_ACTOR_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Headers for an internal call made BY an automated policy, never by a person.
pub(crate) fn policy_headers(actor: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(POLICY_ACTOR_HEADER, axum::http::HeaderValue::from_static(actor));
    headers
}

/// Stamp a verified member identity onto headers for an INTERNAL call made on
/// that member's behalf (a Messages post delivered to a worker). Inbound copies
/// of these headers are stripped by the middleware, so only server code can
/// produce them.
pub(crate) fn stamp_member_headers(headers: &mut HeaderMap, email: &str, scope: &MemberScope) {
    use axum::http::HeaderValue;
    let mut put = |k: &'static str, v: &str| {
        if let Ok(v) = HeaderValue::from_str(v) {
            headers.insert(k, v);
        }
    };
    put(VERIFIED_MEMBER_HEADER, "1");
    put(MEMBER_ACTOR_HEADER, &format!("member:{email}"));
    put(MEMBER_SCOPE_LEVEL_HEADER, scope.level());
    put(MEMBER_SCOPE_NAME_HEADER, scope.name());
    put("x-amux-session", &format!("member:{email}"));
}

/// The resource boundary granted to a local/Tailscale member.
///
/// This is deliberately separate from `role`: every invitee remains a
/// non-admin `member`, while scope answers which workers (and therefore which
/// cards) that member can reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemberScope {
    Global,
    Group(String),
    Worker(String),
}

impl MemberScope {
    pub(crate) fn level(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Group(_) => "group",
            Self::Worker(_) => "worker",
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Global => "",
            Self::Group(name) | Self::Worker(name) => name,
        }
    }

    pub(crate) fn is_global(&self) -> bool {
        matches!(self, Self::Global)
    }

    pub(crate) fn allows_worker(&self, worker: &str) -> bool {
        match self {
            Self::Global => true,
            Self::Worker(name) => name.eq_ignore_ascii_case(worker),
            Self::Group(group) => super::session_verbs::lane_groups(worker).contains(group),
        }
    }
}

pub(crate) fn parse_member_scope(level: &str, name: &str) -> Option<MemberScope> {
    match level.trim().to_ascii_lowercase().as_str() {
        "global" if name.trim().is_empty() => Some(MemberScope::Global),
        "group" if !name.trim().is_empty() => {
            Some(MemberScope::Group(name.trim().to_ascii_lowercase()))
        }
        "worker" if !name.trim().is_empty() => Some(MemberScope::Worker(name.trim().to_string())),
        _ => None,
    }
}

/// Read only the headers installed by [`local_member_identity`]. An inbound
/// copy is removed before cookie verification, so handlers can safely use this
/// helper for filtering as well as admission.
pub(crate) fn local_member_scope(headers: &HeaderMap) -> Option<MemberScope> {
    if !is_verified_local_member(headers) {
        return None;
    }
    let level = headers
        .get(MEMBER_SCOPE_LEVEL_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("global");
    let name = headers
        .get(MEMBER_SCOPE_NAME_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // A corrupt/unknown stored value must never widen to global. New writes
    // are validated, but fail closed if an operator edited the DB by hand.
    parse_member_scope(level, name)
        .or_else(|| Some(MemberScope::Worker("__invalid_member_scope__".into())))
}

/// Team assignment resolved from server-installed identity headers.  Scope is
/// enforced independently above, while this metadata lets the UI explain why
/// a member has that access without exposing the org administration APIs.
pub(crate) fn local_member_team(headers: &HeaderMap) -> Option<Value> {
    if !is_verified_local_member(headers) {
        return None;
    }
    let id = headers.get(MEMBER_TEAM_ID_HEADER)?.to_str().ok()?;
    let encoded = headers.get(MEMBER_TEAM_NAME_B64_HEADER)?.to_str().ok()?;
    let name = String::from_utf8(base64url_decode(encoded).ok()?).ok()?;
    (!id.is_empty()).then(|| json!({"id": id, "name": name}))
}

pub(crate) fn scoped_worker_names(scope: &MemberScope) -> Vec<String> {
    match scope {
        MemberScope::Global => Vec::new(),
        MemberScope::Worker(worker) => vec![worker.clone()],
        MemberScope::Group(group) => {
            let blocked = super::groups::blocked_names(&super::groups::amux_home());
            let mut workers: Vec<String> =
                std::fs::read_dir(super::groups::amux_home().join("sessions"))
                    .ok()
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .filter_map(|entry| {
                        let path = entry.path();
                        (path.extension().and_then(|ext| ext.to_str()) == Some("env"))
                            .then(|| path.file_stem()?.to_str().map(str::to_string))
                            .flatten()
                    })
                    .filter(|worker| {
                        !blocked.contains(worker)
                            && super::session_verbs::lane_groups(worker).contains(group)
                    })
                    .collect();
            workers.sort();
            workers.dedup();
            workers
        }
    }
}

fn forbidden(scope: &MemberScope, resource: &str) -> Response {
    err(
        StatusCode::FORBIDDEN,
        json!({
            "error": "outside local member access scope",
            "scope_level": scope.level(),
            "scope_name": scope.name(),
            "resource": resource,
        }),
    )
}

fn resolved_worker_name(conn: &rusqlite::Connection, target: &str) -> Option<String> {
    conn.query_row(
        "SELECT display_name FROM _amux_workers WHERE id=?1 OR display_name=?1 LIMIT 1",
        [target],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
    .or_else(|| {
        super::groups::amux_home()
            .join("sessions")
            .join(format!("{target}.env"))
            .is_file()
            .then(|| target.to_string())
    })
}

/// What the owner opened (`may`, comma-separated) that this request is for, if anything.
fn opened_to_members(may: &str, method: &Method, path: &str) -> Option<&'static str> {
    let on = |what: &str| may.split(',').any(|x| x.trim().eq_ignore_ascii_case(what));
    if path == "/api/cal-events" && *method == Method::GET && on("calendar") {
        return Some("calendar");
    }
    ((path == "/api/signatures" || path.starts_with("/api/signatures/")) && on("signatures")).then_some("signatures")
}

/// Route-level guard for scoped invitees. Handlers that return collections or
/// accept a new worker assignment also intersect/validate inside the handler;
/// this guard closes every direct-by-id path before it can read or mutate.
pub(crate) fn authorize_local_member_request(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
) -> Option<Response> {
    let scope = local_member_scope(headers)?;
    let path = uri.path();

    // A person's own second factor (mfa.rs): every handler acts on the caller
    // alone, so any member, auditors and scoped members included, reaches it.
    if path == "/api/mfa" || path.starts_with("/api/mfa/") {
        return None;
    }

    // An auditor reads the record and nothing else, whatever their scope.
    if local_member_is_auditor(headers) {
        return (!auditor_may(method, path)).then(|| {
            super::governance::counters::bump(&super::governance::counters::AUDITOR_REFUSED, 1);
            tracing::warn!(path, method = %method, verdict = "auditor_refused", measured = true, n_considered = 1,
                "an auditor asked for something outside the audit record");
            err(StatusCode::FORBIDDEN, json!({
                "error": "an auditor reads the audit record and changes nothing",
                "code": "auditor_read_only",
                "resource": path,
            }))
        });
    }

    // Membership and invite administration is an owner capability, not a
    // consequence of seeing the whole workspace.
    if path == "/api/org" || path.starts_with("/api/org/") {
        return Some(forbidden(&scope, "organization administration"));
    }
    // Moving a whole server (every card, contact and memory out, or rows in)
    // is the host owner's alone, whatever the member's scope.
    if path == "/api/move" || path.starts_with("/api/move/") {
        return Some(forbidden(&scope, "server move (export/import)"));
    }
    if scope.is_global() {
        // Global members created before AMUX-5334 got host-level access by
        // default. Say so once per process, where an operator will see it.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(verdict = "global_member_active",
                "a Global-scope member is using this instance: Global includes every worker and /api/fs/* \
                 on the host filesystem. Review members in Settings > Workspace access (AMUX-5334)");
        }
        return None;
    }

    if path == "/api/identity" || path == "/api/events" {
        return None;
    }
    // Realtime rooms (api/rt.rs) check every join against the file rules and
    // this member's grant, and refuse a scoped member's ops (read-only), so
    // the transport itself is admitted here. /api/debug/rt is not.
    if path == "/api/rt" || path == "/api/rt/events" || path == "/api/rt/send" {
        return None;
    }
    // Held external email (governance PR 6, email_scope.rs): the list and the
    // two decisions are admitted, and each handler filters and refuses by this
    // member's scope. Every other /api/email/ route stays refused below.
    // AMUX_EMAIL_APPROVAL_SCOPE=off keeps the previous refusal.
    if super::email_scope::mode() != super::worker_identity::Mode::Off {
        let held = (path == "/api/email/approvals" && *method == Method::GET)
            || ((path.starts_with("/api/email/approve/") || path.starts_with("/api/email/reject/"))
                && *method == Method::POST);
        if held {
            return None;
        }
    }
    // Reviews (reviews.rs): the list is filtered to this member's workers, and
    // only the reviewer a request names can answer it.
    if path == "/api/reviews" || path.starts_with("/api/reviews/") {
        return None;
    }
    // Messages (conversations.rs): every handler checks the conversation
    // against this member's scope before reading or writing.
    if path == "/api/conversations" || path.starts_with("/api/conversations/") {
        return None;
    }
    // Apps: a member opens the ones inside amux that the owner approved and a worker in their
    // grant built. The list filters itself (public_links.rs `list`). Publishing, approving,
    // renaming and removing stay the owner's. What a person may do inside an app is the app's
    // to decide, from the name amux gives it (X-Amux-Viewer).
    if path == "/api/page-links" && *method == Method::GET {
        return None;
    }
    // What the owner opened to everybody here (AMUX_MEMBERS_MAY, nothing by default): reading the
    // calendar, which is one for the whole server, and Signatures, where a member has the
    // documents they started and no one else's (signatures/mod.rs `member_may`).
    match opened_to_members(&super::settings::effective_env(&super::groups::amux_home(), "AMUX_MEMBERS_MAY").unwrap_or_default(), method, path) {
        Some("calendar") => return None,
        Some(_) => {
            let ok = super::signatures::member_may(state, &super::groups::amux_home(), headers, method, path);
            return (!ok).then(|| forbidden(&scope, "a document somebody else started, or Signatures settings"));
        }
        None => {}
    }
    // Pipelines: the handler shows a member the lands of the workers in their grant and names
    // nobody else (pipelines.rs `Viewer`).
    if matches!(path, "/api/pipelines" | "/api/pipelines/search") && *method == Method::GET {
        return None;
    }
    if let Some(id) = path.strip_prefix("/api/page-links/").and_then(|r| r.strip_suffix("/open")) {
        let ok = *method == Method::POST && super::static_files::public_links::member_app(&scope, id).is_some();
        return (!ok).then(|| forbidden(&scope, "an app your workers did not build"));
    }
    // The Ledger tab (ledger_view.rs): every one of these handlers shows a
    // member the lineage of the workers in their grant and masks the rest. The
    // raw rows, the chain checks and the package stay the owner's, an admin's
    // or an auditor's.
    if (*method == Method::GET && super::ledger_view::member_paths(path)) || (*method == Method::POST && path == super::ledger_view::ASK) {
        return None;
    }
    // How the screen is laid out: prefs.rs answers a member with those keys and no other, and
    // intent/home names the screen that opens first. Refused, the page stayed empty for 21 seconds
    // and then opened as the owner's full console (practice AWS server, 2026-12-26).
    if matches!(path, "/api/prefs" | "/api/intent/home") && *method == Method::GET {
        return None;
    }
    if path == "/api/sessions" {
        return (*method != Method::GET).then(|| forbidden(&scope, "fleet mutation"));
    }
    if let Some(rest) = path.strip_prefix("/api/sessions/") {
        let worker = rest.split('/').next().unwrap_or("");
        return (!scope.allows_worker(worker)).then(|| forbidden(&scope, worker));
    }
    if path == "/api/workers" || path == "/api/workers/" {
        return Some(forbidden(&scope, "worker registry"));
    }
    if let Some(rest) = path.strip_prefix("/api/workers/") {
        let target = rest.split('/').next().unwrap_or("");
        let allowed = state
            .store
            .read()
            .ok()
            .and_then(|conn| resolved_worker_name(&conn, target))
            .is_some_and(|worker| scope.allows_worker(&worker));
        return (!allowed).then(|| forbidden(&scope, target));
    }
    if path == "/api/board" || path == "/api/board/" {
        // GET is filtered below; POST validates the requested session in the
        // handler before it writes.
        return (!matches!(*method, Method::GET | Method::POST))
            .then(|| forbidden(&scope, "board"));
    }
    if matches!(
        path,
        "/api/board/statuses"
            | "/api/board/session-gates"
            | "/api/board/contract"
            | "/api/board/orchestrations"
            | "/api/board/themes"
    ) && *method == Method::GET
    {
        return None;
    }
    if (path == "/api/board/statuses" || path == "/api/board/session-gates")
        && *method != Method::GET
    {
        return Some(forbidden(&scope, path));
    }
    if path == "/api/board/export" && *method == Method::GET {
        return None;
    }
    if matches!(
        path,
        "/api/board/needsyou"
            | "/api/board/ready"
            | "/api/board/bulk-migrate"
            | "/api/board/clear-done"
    ) || path.starts_with("/api/board/statuses/")
        || path.starts_with("/api/board/session-gates/")
        || path == "/api/board/commit-mentions"
        || path == "/api/board/deleted-substrate"
    {
        return Some(forbidden(&scope, path));
    }
    if let Some(rest) = path.strip_prefix("/api/board/") {
        let id = rest.split('/').next().unwrap_or("");
        let session: Option<Option<String>> = state.store.read().ok().and_then(|conn| {
            conn.query_row(
                "SELECT session FROM issues WHERE id=?1 AND deleted IS NULL",
                [id],
                |row| row.get(0),
            )
            .optional()
            .ok()
        });
        return match session {
            Some(Some(worker)) if scope.allows_worker(&worker) => None,
            Some(_) => Some(forbidden(&scope, id)),
            // Preserve the handler's own 404 for an unknown id.
            None => None,
        };
    }
    if matches!(
        path,
        "/api/groups" | "/api/groups/" | "/api/tags" | "/api/tags/"
    ) && *method == Method::GET
    {
        return None;
    }
    // Scope writes (the Chat toggle writes a worker's env): scope.rs checks the
    // body against the member's grant (worker level, inside the grant only).
    if path == "/api/scope" && *method == Method::PUT {
        return None;
    }
    // READ access to files under the working directories of the workers the
    // grant covers (AC-482): a group member ("Morgan sees everything in the
    // contoso group", the owner 2026-10-07) needs the group's documents, not only
    // its workers and cards. GET only; uploads, renames and deletes stay
    // denied below. The path is canonicalized, so ".." cannot climb out.
    if *method == Method::GET {
        if let Some(target) = member_file_target(path, uri) {
            let allowed = scoped_worker_dirs(&scope);
            let ok = canonical_or_lexical(&target)
                .is_some_and(|t| allowed.iter().any(|d| t.starts_with(d)));
            if ok {
                return None;
            }
            tracing::warn!(path = %target.display(), scope_level = scope.level(), scope_name = scope.name(),
                verdict = "member_file_outside_grant", "scoped member file read refused");
            return Some(forbidden(&scope, "a file outside your workers' folders"));
        }
    }

    Some(forbidden(&scope, path))
}

/// The file a read route is about, for the scoped-member file rule.
fn member_file_target(path: &str, uri: &Uri) -> Option<std::path::PathBuf> {
    if let Some(rest) = path.strip_prefix("/api/file/raw-path/") {
        let decoded = super::fs::parse_qs(&format!("p={}", rest.replace('+', "%2B")))
            .into_iter().next().map(|(_, v)| v).unwrap_or_default();
        return Some(std::path::PathBuf::from(format!("/{}", decoded.trim_start_matches('/'))));
    }
    let reads = ["/api/file", "/api/file/", "/api/file/raw", "/api/file/hls", "/api/file/xlsx", "/api/file/vtt", "/api/file/history", "/api/file/creator",
                 "/api/fs/read", "/api/fs/list"];
    if !reads.contains(&path) {
        return None;
    }
    let qs = super::fs::parse_qs(uri.query().unwrap_or(""));
    qs.into_iter().find(|(k, _)| k == "path").map(|(_, v)| std::path::PathBuf::from(v))
}

fn canonical_or_lexical(p: &std::path::Path) -> Option<std::path::PathBuf> {
    if !p.is_absolute() {
        return None;
    }
    if let Ok(c) = std::fs::canonicalize(p) {
        return Some(c);
    }
    // A path that does not exist yet: resolve lexically, refusing any "..".
    if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    Some(p.to_path_buf())
}

/// Working directories (CC_DIR) of the workers a scope covers, canonicalized.
pub(crate) fn scoped_worker_dirs(scope: &MemberScope) -> Vec<std::path::PathBuf> {
    let sessions = super::groups::amux_home().join("sessions");
    scoped_worker_names(scope)
        .into_iter()
        .filter_map(|w| {
            let env = std::fs::read_to_string(sessions.join(format!("{w}.env"))).ok()?;
            let dir = env.lines().find_map(|l| l.strip_prefix("CC_DIR="))?;
            let dir = dir.trim().trim_matches('"').trim_matches('\'');
            (!dir.is_empty() && dir != "/").then(|| canonical_or_lexical(std::path::Path::new(dir)))?
        })
        .collect()
}

#[derive(Debug)]
struct MemberIdentity {
    id: String,
    email: String,
    scope: MemberScope,
    team_id: String,
    team_name: String,
    admin: bool,
    auditor: bool,
    session: super::mfa::SessionFacts,
    /// When this sign-in was last used, as saved (org_sessions.rs).
    seen_at: Option<i64>,
}

impl MemberIdentity {
    /// What this member may do, as one comparable string: a change means open connections are stale.
    fn grant(&self) -> String {
        format!("{}|{}|{}|{}|{}", self.id, self.scope.level(), self.scope.name(), self.admin, self.auditor)
    }
}

#[cfg(test)]
pub(crate) fn test_member_headers(email: &str, admin: bool) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(VERIFIED_MEMBER_HEADER, HeaderValue::from_static("1"));
    h.insert(MEMBER_ACTOR_HEADER, HeaderValue::from_str(&format!("member:{email}")).unwrap());
    if admin {
        h.insert(MEMBER_ADMIN_HEADER, HeaderValue::from_static("1"));
    }
    h
}

/// A verified member the host owner made an admin. An admin can do what only the
/// owner could (managing vault secrets), and keeps their own name in every log.
pub(crate) fn local_member_is_auditor(headers: &HeaderMap) -> bool {
    is_verified_local_member(headers)
        && headers.get(MEMBER_AUDITOR_HEADER).and_then(|v| v.to_str().ok()) == Some("1")
}

/// What an auditor may reach: reads of the record, never a write.
pub(crate) fn auditor_may(method: &Method, path: &str) -> bool {
    // A question about the record is a read that needs a body.
    if *method == Method::POST && path == super::ledger_view::ASK {
        return true;
    }
    if *method != Method::GET && *method != Method::HEAD {
        return false;
    }
    path == "/api/identity"
        || path == "/api/ledger"
        || path.starts_with("/api/ledger/")
        || path.starts_with("/api/trace/")
        || path == "/api/approvals/cards"
        || path == "/api/security/at-rest"
        || path == "/api/audit"
        || path.starts_with("/api/audit/")
        || path == "/api/contract/counters"
        // The compliance views (governance PR 21) are reads of the same record.
        || path.starts_with("/api/compliance/")
}

/// Whether this member's session has proved a second factor (mfa.rs).
pub(crate) fn local_member_session_mfa(headers: &HeaderMap) -> bool {
    is_verified_local_member(headers)
        && headers.get(MEMBER_SESSION_MFA_HEADER).and_then(|v| v.to_str().ok()) == Some("1")
}

/// The session token a verified member's cookie carries, so a handler can mark
/// that session (mfa.rs). `None` for a tailnet sign-in, which has no cookie.
pub(crate) fn local_member_session_token(headers: &HeaderMap) -> Option<String> {
    if !is_verified_local_member(headers) {
        return None;
    }
    member_cookie(headers).map(str::to_string)
}

/// Who [`signed_in_member`] found.
pub(crate) struct SignedIn {
    pub email: String,
    /// Their session's public id.
    pub session: String,
    /// The person they are here, and in every workspace (people.rs).
    pub person: String,
    pub global_person: Option<String>,
}

/// The email of the member whose session these headers carry, for a public
/// route outside [`local_member_identity`] (an app's "Sign in with amux").
/// `Err` is the step that session still owes (sso, a second factor).
///
/// Answers only when the address is proven: single sign-on said so, or the owner made the
/// invite for it. An open invite takes any address the person types.
pub(crate) async fn signed_in_member(state: &AppState, headers: &HeaderMap, path: &str) -> Result<Option<SignedIn>, Box<Response>> {
    let Some(token) = member_cookie(headers).map(str::to_string) else { return Ok(None) };
    let Ok(Ok(Some(m))) = lookup_member(state, &token).await else { return Ok(None) };
    if let Some(owed) = super::mfa::member_gate(&Method::GET, path, m.session) {
        return Err(Box::new(owed));
    }
    let (t, email) = (token.clone(), m.email.clone());
    let proven = state.store.read_async(move |c| Ok(c.query_row(
        "SELECT 1 FROM org_invites WHERE token = ?1 AND (via = 'sso' OR lower(email) = lower(?2))",
        [&t, &email], |_| Ok(())).optional()?.is_some())).await.unwrap_or(false);
    if !proven {
        tracing::info!(target: "amux::local_invite", verdict = "member_email_unproven", member_id = %m.id, measured = true, n_considered = 1,
            "a member who joined by an open invite asked an app to trust their address");
        return Err(Box::new(err(StatusCode::FORBIDDEN, json!({"code": "email_unproven",
            "error": "you joined with an open invite, so your address is not confirmed; use single sign-on or an invite made for your address"}))));
    }
    let (t, member) = (token.clone(), m.id.clone());
    let person = super::mfa::write_value(state, move |c| {
        let p = super::people::of_session(c, &t, &member, chrono::Utc::now().timestamp())?;
        Ok(json!({"ok": true, "global": super::people::global_id(c, &p)?, "person": p}))
    }).await.map_err(|e| Box::new(err(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": format!("your account could not be read: {e}")}))))?;
    Ok(Some(SignedIn {
        email: m.email,
        session: super::org_sessions::public_id(&token),
        person: person["person"].as_str().unwrap_or_default().to_string(),
        global_person: person["global"].as_str().map(str::to_string),
    }))
}

/// The cookie that signs a member in, for a session minted elsewhere (sso.rs).
pub(crate) fn member_cookie_header(token: &str, max_age_secs: i64) -> String {
    format!("{MEMBER_COOKIE}={token}; Path=/; Max-Age={max_age_secs}; HttpOnly; Secure; SameSite=Lax")
}

pub(crate) fn local_member_is_admin(headers: &HeaderMap) -> bool {
    is_verified_local_member(headers)
        && headers.get(MEMBER_ADMIN_HEADER).and_then(|v| v.to_str().ok()) == Some("1")
}

fn member_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').find_map(|part| {
                let (name, value) = part.trim().split_once('=')?;
                (name == MEMBER_COOKIE && !value.is_empty()).then_some(value)
            })
        })
}

/// A cookie with this name remains significant even after its backing member
/// is deleted. Static shell serving uses the distinction between "no member
/// session" and "a revoked member session" so a reload cannot silently turn
/// a revoked invitee into the owner.
pub(crate) fn has_local_member_cookie(headers: &HeaderMap) -> bool {
    member_cookie(headers).is_some()
}

/// The member this session token belongs to now. `None`: removed, offboarded, expired or never valid.
async fn lookup_member(state: &AppState, token: &str) -> Result<anyhow::Result<Option<MemberIdentity>>, tokio::task::JoinError> {
    lookup_member_within(state, token, super::org_sessions::idle_secs()).await
}

/// The member id this session token signs in now, or None. A store that cannot be read
/// answers None too: an unchecked session may have ended.
pub(crate) async fn member_of_token(state: &AppState, token: &str) -> Option<String> {
    match lookup_member(state, token).await {
        Ok(Ok(m)) => m.map(|m| m.id),
        _ => {
            tracing::warn!(target: "amux::local_invite", measured = false, verdict = "member_session_unread", "a member's session could not be checked");
            None
        }
    }
}

/// `idle`: seconds a sign-in from an invite may go unused, 0 for no limit.
async fn lookup_member_within(state: &AppState, token: &str, idle: i64) -> Result<anyhow::Result<Option<MemberIdentity>>, tokio::task::JoinError> {
    let (store, token) = (state.store.clone(), token.to_string());
    tokio::task::spawn_blocking(move || -> anyhow::Result<Option<MemberIdentity>> {
        let conn = store.read()?;
        Ok(conn.query_row(
            &format!("SELECT m.id, m.email, \
                    CASE WHEN t.id IS NOT NULL THEN t.scope_level \
                         WHEN COALESCE(m.team_id,'')='' THEN m.scope_level ELSE 'worker' END, \
                    CASE WHEN t.id IS NOT NULL THEN t.scope_name \
                         WHEN COALESCE(m.team_id,'')='' THEN m.scope_name ELSE '__invalid_team_scope__' END, \
                    COALESCE(t.id,''), COALESCE(t.name,''), COALESCE(m.role,'member'), \
                    COALESCE(i.via,'invite'), i.mfa_at IS NOT NULL, \
                    EXISTS(SELECT 1 FROM mfa_factors f WHERE f.subject='member:'||m.email AND f.confirmed_at IS NOT NULL), i.seen_at \
             FROM org_invites i JOIN org_members m ON m.id=i.used_by \
             LEFT JOIN org_teams t ON t.id=m.team_id \
             WHERE i.token=?1 AND i.used_at IS NOT NULL AND {}", super::org_sessions::live_sql("?2", "?3")),
            rusqlite::params![&token, chrono::Utc::now().timestamp(), idle],
            |row| {
                let level: String = row.get(2)?;
                let name: String = row.get(3)?;
                let role: String = row.get(6)?;
                // An admin with a narrowed scope is a contradiction: a group's
                // member must not reach the whole server's secrets.
                let admin = role == "admin" && level == "global";
                Ok(MemberIdentity {
                    admin,
                    auditor: role == "auditor",
                    id: row.get(0)?,
                    email: row.get(1)?,
                    // Corrupt rows fail closed. Defaulting here to Global
                    // would turn a typo or partial manual migration into the
                    // broadest possible grant.
                    scope: parse_member_scope(&level, &name)
                        .unwrap_or(MemberScope::Worker("__invalid_member_scope__".into())),
                    team_id: row.get(4)?,
                    team_name: row.get(5)?,
                    session: super::mfa::SessionFacts {
                        via_sso: row.get::<_, String>(7)? == "sso",
                        mfa_ok: row.get(8)?,
                        enrolled: row.get(9)?,
                    },
                    seen_at: row.get(10)?,
                })
            },
        ).optional()?)
    }).await
}

/// How often an open connection re-reads the membership it was opened with.
const MEMBER_WATCH: std::time::Duration = std::time::Duration::from_secs(5);

/// An open connection is authorized once, when it opens. This ends it when that stops being true:
/// the member was removed, offboarded or expired, or their role or scope changed. The client then
/// reconnects and is authorized as what they are now. Read, not event-driven, because not every
/// writer (offboarding, SCIM, an SSO expiry) publishes an event.
#[derive(Clone)]
pub(crate) struct MemberWatch {
    state: AppState,
    token: String,
    grant: String,
}

impl MemberWatch {
    pub(crate) async fn ended(self) {
        loop {
            tokio::time::sleep(MEMBER_WATCH).await;
            let now = match lookup_member(&self.state, &self.token).await {
                Ok(Ok(m)) => m.map(|m| m.grant()),
                _ => None, // unreadable: end it, a valid member reconnects at once
            };
            if now.as_deref() != Some(self.grant.as_str()) {
                tracing::info!(target: "amux::local_invite", verdict = "member_connection_ended", removed = now.is_none(),
                    "an open connection's member was removed or their access changed; closed");
                return;
            }
        }
    }
}

/// What a request may still reach with a member cookie that names nobody: the sign-in and public
/// pages, and the identity answer the sign-in door reads to learn that the member is gone.
fn open_to_a_former_member(method: &Method, path: &str) -> bool {
    if ["/invite/", "/pub/", "/s/", "/api/share/", "/api/branding/", "/api/bridge/hook/"].iter().any(|p| path.starts_with(p)) {
        return true;
    }
    let reads = method == Method::GET || method == Method::HEAD;
    reads && (matches!(path, "/api/identity" | "/api/release-notes" | "/api/calendar.ics") || !(path.starts_with("/api/") || path.starts_with("/tools/")))
}

/// A member cookie that could not be verified is never the owner.
///
/// With an owner token, `require_bearer` already refuses it. Behind a sign-in door there is none
/// (AMUX_AUTH_TOKEN=none) and whoever reaches amux locally is trusted, so this request used to fall
/// through as the HOST OWNER: the door caches a membership for a minute, and for that minute a
/// teammate limited to one worker, just removed, could read and change everything (2026-12-19).
/// The cookie is cleared so a browser on an unprotected local host recovers on its next request.
fn refuse_unverified_member(state: &AppState, method: &Method, path: &str, why: &'static str) -> Option<Response> {
    if state.auth_token.is_some() || open_to_a_former_member(method, path) {
        return None;
    }
    tracing::warn!(target: "amux::local_invite", verdict = "former_member_refused", why, path, "a member cookie that names no current member was refused");
    Some((
        StatusCode::UNAUTHORIZED,
        [(header::SET_COOKIE, member_cookie_header("", 0))],
        Json(json!({"error": "unauthorized", "reason": "member_session_ended", "recovery": "open_owner_or_invite_link"})),
    ).into_response())
}

/// Resolve a local invitee before auth and before the request logger.
///
/// A used invite is the durable session capability. Joining through
/// `org_members` on every request makes member deletion immediate revocation.
/// Verified headers then feed both `/api/identity` and the existing request-log
/// caller resolution; no parallel identity/logging substrate is introduced.
pub async fn local_member_identity(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    // Never trust the internal marker from the wire.
    req.headers_mut().remove(VERIFIED_MEMBER_HEADER);
    req.headers_mut().remove(MEMBER_SCOPE_LEVEL_HEADER);
    req.headers_mut().remove(MEMBER_SCOPE_NAME_HEADER);
    req.headers_mut().remove(MEMBER_ACTOR_HEADER);
    req.headers_mut().remove(MEMBER_TEAM_ID_HEADER);
    req.headers_mut().remove(MEMBER_TEAM_NAME_B64_HEADER);
    req.headers_mut().remove(MEMBER_ADMIN_HEADER);
    req.headers_mut().remove(MEMBER_AUDITOR_HEADER);
    req.headers_mut().remove(MEMBER_SESSION_MFA_HEADER);
    req.headers_mut().remove(POLICY_ACTOR_HEADER);
    req.headers_mut().remove(super::human_proof::OWNER_PROOF_HEADER);
    // A published app's credential (governance PR 5): resolved here, before
    // the request logger and auth, so both see `app:<id>` as the caller and
    // no handler ever sees the token.
    super::app_identity::resolve(req.headers_mut());
    req.headers_mut().remove("x-amux-user-id");
    req.headers_mut().remove("x-amux-user-email");
    // A tailnet login proves the person on every request, so how long they were away ends nothing.
    let mut idle = super::org_sessions::idle_secs();
    let token = match member_cookie(req.headers()).map(str::to_string) {
        Some(token) => token,
        None => match tailnet_member_token(&state, tailnet_request_facts(&req)).await {
            Some(token) => {
                idle = 0;
                token
            }
            None => return next.run(req).await,
        },
    };
    let identity = lookup_member_within(&state, &token, idle).await;
    let member = match identity {
        Ok(Ok(Some(member))) => member,
        Ok(Ok(None)) => return match refuse_unverified_member(&state, req.method(), req.uri().path(), "no_such_member") {
            Some(refused) => refused,
            None => next.run(req).await,
        },
        Ok(Err(e)) => {
            tracing::warn!(target: "amux::local_invite", verdict = "identity_lookup_failed", error = %e, "local member cookie could not be verified");
            return match refuse_unverified_member(&state, req.method(), req.uri().path(), "identity_lookup_failed") { Some(refused) => refused, None => next.run(req).await };
        }
        Err(e) => {
            tracing::warn!(target: "amux::local_invite", verdict = "identity_lookup_failed", error = %e, "local member identity task failed");
            return match refuse_unverified_member(&state, req.method(), req.uri().path(), "identity_lookup_failed") { Some(refused) => refused, None => next.run(req).await };
        }
    };
    let Ok(id) = HeaderValue::from_str(&member.id) else {
        tracing::warn!(target: "amux::local_invite", verdict = "member_header_rejected", field = "id", "stored local member identity is not a valid HTTP header");
        return match refuse_unverified_member(&state, req.method(), req.uri().path(), "member_header_rejected") { Some(refused) => refused, None => next.run(req).await };
    };
    let Ok(email) = HeaderValue::from_str(&member.email) else {
        tracing::warn!(target: "amux::local_invite", verdict = "member_header_rejected", field = "email", member_id = %member.id, "stored local member identity is not a valid HTTP header");
        return match refuse_unverified_member(&state, req.method(), req.uri().path(), "member_header_rejected") { Some(refused) => refused, None => next.run(req).await };
    };
    // SSO required, or a second factor owed (governance PR 20, mfa.rs).
    if let Some(refused) = super::mfa::member_gate(req.method(), req.uri().path(), member.session) {
        tracing::info!(target: "amux::local_invite", verdict = "member_session_step_owed", member_id = %member.id,
            path = %req.uri().path(), "a member session owes a sign-in step");
        return refused;
    }
    if super::org_sessions::seen_is_old(member.seen_at, chrono::Utc::now().timestamp(), super::org_sessions::idle_secs()) {
        super::org_sessions::seen(&state, &token).await;
    }
    req.headers_mut()
        .insert(VERIFIED_MEMBER_HEADER, HeaderValue::from_static("1"));
    if member.session.mfa_ok {
        req.headers_mut().insert(MEMBER_SESSION_MFA_HEADER, HeaderValue::from_static("1"));
    }
    if member.admin {
        req.headers_mut().insert(MEMBER_ADMIN_HEADER, HeaderValue::from_static("1"));
    }
    if member.auditor {
        req.headers_mut().insert(MEMBER_AUDITOR_HEADER, HeaderValue::from_static("1"));
    }
    req.headers_mut().insert(
        MEMBER_SCOPE_LEVEL_HEADER,
        HeaderValue::from_static(member.scope.level()),
    );
    if !member.scope.name().is_empty() {
        let Ok(scope_name) = HeaderValue::from_str(member.scope.name()) else {
            tracing::warn!(target: "amux::local_invite", verdict = "member_header_rejected", field = "scope_name", member_id = %member.id, "stored local member scope is not a valid HTTP header");
            return match refuse_unverified_member(&state, req.method(), req.uri().path(), "member_header_rejected") { Some(refused) => refused, None => next.run(req).await };
        };
        req.headers_mut()
            .insert(MEMBER_SCOPE_NAME_HEADER, scope_name);
    }
    req.headers_mut().insert("x-amux-user-id", id);
    req.headers_mut().insert("x-amux-user-email", email);
    if !member.team_id.is_empty() {
        let (Ok(team_id), Ok(team_name)) = (
            HeaderValue::from_str(&member.team_id),
            HeaderValue::from_str(&base64url_nopad(member.team_name.as_bytes())),
        ) else {
            tracing::warn!(target: "amux::local_invite", verdict = "member_header_rejected", field = "team", member_id = %member.id, "stored local member team is not a valid HTTP header");
            return match refuse_unverified_member(&state, req.method(), req.uri().path(), "member_header_rejected") { Some(refused) => refused, None => next.run(req).await };
        };
        req.headers_mut().insert(MEMBER_TEAM_ID_HEADER, team_id);
        req.headers_mut()
            .insert(MEMBER_TEAM_NAME_B64_HEADER, team_name);
    }
    if let Ok(actor) = HeaderValue::from_str(&format!("member:{}", member.email)) {
        req.headers_mut().insert(MEMBER_ACTOR_HEADER, actor);
    }
    if !req.headers().contains_key("x-amux-worker") && !req.headers().contains_key("x-amux-session")
    {
        if let Ok(actor) = HeaderValue::from_str(&format!("member:{}", member.email)) {
            req.headers_mut().insert("x-amux-session", actor);
        }
    }
    let watch = MemberWatch { state: state.clone(), token, grant: member.grant() };
    req.extensions_mut().insert(watch.clone());
    let response = next.run(req).await;
    // A live event stream outlives this check, so it carries its own.
    let streams = response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|t| t.starts_with("text/event-stream"));
    if !streams {
        return response;
    }
    use futures::StreamExt;
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, axum::body::Body::from_stream(body.into_data_stream().take_until(Box::pin(watch.ended()))))
}

// ---- tailnet sign-in (AC-439, MP-1) ---------------------------------------
//
// A person on the tailnet whose Tailscale login matches an accepted member
// signs in as that member with no cookie. Off unless
// AMUX_TAILNET_MEMBER_AUTH=1. The login comes from the local tailscaled
// (`whois` on the socket peer), never from a header. No cookie is minted:
// the answer is cached per address for TAILNET_LOGIN_TTL, so removing a
// person from the tailnet revokes them within that window even where the
// server is reachable another way. Deleting the member revokes at once,
// because the token is looked up on every request.

const TAILNET_LOGIN_TTL: std::time::Duration = std::time::Duration::from_secs(60);

type LoginCache = std::collections::HashMap<std::net::IpAddr, (std::time::Instant, Option<String>)>;

fn login_cache() -> &'static Mutex<LoginCache> {
    static CACHE: std::sync::OnceLock<Mutex<LoginCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LoginCache::new()))
}

#[cfg(test)]
tokio::task_local! {
    /// Test seam: (peer, login) as tailscaled would report them.
    pub(crate) static TEST_TAILNET_LOGIN: (std::net::IpAddr, String);
}

/// `Some((peer, login, fresh))` when the request is a tailnet request and the
/// lookup completed; `fresh` is false for a cache hit.
/// What the tailnet sign-in needs from a request, read before any await so
/// the middleware future does not hold the (non-Sync) request across one.
struct TailnetFacts {
    owner_credential: bool,
    peer: Option<std::net::IpAddr>,
}

fn tailnet_request_facts(req: &Request) -> TailnetFacts {
    let owner_query = req
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|kv| kv.starts_with("_token=")));
    TailnetFacts {
        owner_credential: req.headers().contains_key(header::AUTHORIZATION) || owner_query,
        peer: req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| info.0.ip()),
    }
}

async fn tailnet_login(facts: &TailnetFacts) -> Option<(std::net::IpAddr, Option<String>, bool)> {
    #[cfg(test)]
    if let Ok((peer, login)) = TEST_TAILNET_LOGIN.try_with(|v| v.clone()) {
        return Some((peer, Some(login), true));
    }
    if !std::env::var("AMUX_TAILNET_MEMBER_AUTH").is_ok_and(|v| v == "1") {
        return None;
    }
    let peer = facts.peer?;
    if !super::static_files::tailnet_auth::tailnet_ip(peer) {
        return None;
    }
    let now = std::time::Instant::now();
    let cached = login_cache().lock().ok()?.get(&peer).cloned();
    if let Some((at, login)) = cached {
        if now.duration_since(at) < TAILNET_LOGIN_TTL {
            return Some((peer, login, false));
        }
    }
    match super::static_files::tailnet_auth::peer_login(peer).await {
        Ok(login) => {
            if let Ok(mut cache) = login_cache().lock() {
                cache.retain(|_, (at, _)| now.duration_since(*at) < TAILNET_LOGIN_TTL);
                cache.insert(peer, (now, login.clone()));
            }
            Some((peer, login, true))
        }
        Err(reason) => {
            tracing::warn!(target: "amux::local_invite", verdict = "tailnet_member_auth", outcome = "whois_failed", measured = false, %peer, %reason, "tailnet member sign-in could not ask tailscaled; ordinary sign-in still works");
            None
        }
    }
}

/// The invite token of the accepted member whose email is this request's
/// tailnet login. Owner credentials always stay the owner.
async fn tailnet_member_token(state: &AppState, facts: TailnetFacts) -> Option<String> {
    if facts.owner_credential {
        return None;
    }
    let (peer, login, fresh) = tailnet_login(&facts).await?;
    let Some(login) = login else {
        if fresh {
            tracing::info!(target: "amux::local_invite", verdict = "tailnet_member_auth", outcome = "no_person", measured = true, %peer, "tailnet device is tagged, expired or the server owner's; not a member sign-in");
        }
        return None;
    };
    let store = state.store.clone();
    let email = login.clone();
    let token = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<String>> {
        let conn = store.read()?;
        Ok(conn
            .query_row(
                "SELECT i.token FROM org_members m JOIN org_invites i ON i.used_by=m.id \
                 WHERE lower(m.email)=?1 AND i.used_at IS NOT NULL \
                 ORDER BY i.used_at DESC LIMIT 1",
                [&email],
                |row| row.get::<_, String>(0),
            )
            .optional()?)
    })
    .await
    .ok()
    .and_then(|r| r.ok())
    .flatten();
    if fresh {
        let outcome = if token.is_some() { "matched" } else { "unmatched" };
        tracing::info!(target: "amux::local_invite", verdict = "tailnet_member_auth", outcome, measured = true, %peer, login = %login, "tailnet login checked against accepted members");
    }
    token
}

// ---- shared helpers -------------------------------------------------------

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

use super::internal;

fn ev(entity: &str, id: &str, mutation: MutationKind) -> PendingEvent {
    PendingEvent {
        entity_type: EntityType::Other(entity.into()),
        entity_id: id.to_string(),
        mutation,
        payload: None,
    }
}

/// `secrets.token_urlsafe(n)`: n CSPRNG bytes, base64url, no padding.
fn token_urlsafe(nbytes: usize) -> String {
    let mut bytes = vec![0u8; nbytes];
    getrandom::fill(&mut bytes).expect("OS random source");
    base64url_nopad(&bytes)
}

/// Public origin for a link another browser must be able to open.
///
/// HTTP/2 carries the authority and scheme as pseudo-headers; axum exposes
/// them on the URI, not in `HeaderMap`. Browsers negotiate h2 on the Tailscale
/// TLS listener, so reading only `Host` used to mint
/// `http://localhost:8824/invite/...` from the real tailnet dashboard.
/// HTTP/1.1 still supplies `Host`, while a reverse proxy remains authoritative
/// through `X-Forwarded-Proto`. With no protocol signal, HTTPS is the honest
/// default because the production Rust listener is TLS-only.
fn base_url(headers: &HeaderMap, uri: &Uri) -> String {
    let fallback = format!("localhost:{}", crate::config::canonical_port());
    let authority = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| uri.authority().map(|a| a.to_string()));
    let host = match authority {
        Some(authority) => authority,
        None => {
            tracing::warn!(
                target: "amux::local_invite",
                verdict = "origin_fallback",
                fallback = %fallback,
                "invite request carried no HTTP authority; using the canonical localhost origin"
            );
            fallback
        }
    };
    let forwarded = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase);
    let scheme = match forwarded.as_deref().or_else(|| uri.scheme_str()) {
        Some("http") => "http",
        _ => "https",
    };
    format!("{scheme}://{host}")
}

/// Python `_get_org()`: SELECT-or-INSERT the singleton row. Returns whether
/// the row was created (so the write's applied/events stay honest).
fn ensure_org(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM org WHERE id='default'", [], |r| {
        r.get(0)
    })?;
    if n == 0 {
        conn.execute(
            "INSERT INTO org (id, name, created_at) VALUES ('default','My Workspace',?1)",
            [chrono::Utc::now().timestamp()],
        )?;
        return Ok(true);
    }
    Ok(false)
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn valid_email(email: &str) -> bool {
    email.len() <= 254
        && !email.is_empty()
        && !email.chars().any(char::is_whitespace)
        && email.matches('@').count() == 1
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
}

/// Global membership is host-level access, not "sees every card": a Global
/// member passes the per-route guard (`authorize_local_member_request`), so
/// they can drive every worker (which run with this machine's permissions)
/// and use /api/fs/* on the whole host filesystem. So it is granted only on
/// an explicit acknowledgment, never as a default.
///
/// Private security report to info@, 2026-09-19 (AMUX-5334): an invite with no
/// scope silently became Global, and the dashboard preselected the Global
/// "Everyone" team, so the ordinary invite flow handed a collaborator
/// read/write/delete over the owner's filesystem.
pub(crate) const HOST_ACCESS_ACK: &str = "grant_host_access";

fn host_access_refusal(what: &str) -> Value {
    json!({
        "error": format!("{what} is Global scope, which grants host-level access; confirm it explicitly"),
        "code": "global_scope_requires_host_access_ack",
        "grants": "every worker (sending prompts, which run with this machine's permissions) and /api/fs/* on the whole host filesystem",
        "how": format!("send \"{HOST_ACCESS_ACK}\": true to grant it, or choose a worker or group scope"),
    })
}

fn host_access_acknowledged(body: &Value) -> bool {
    body.get(HOST_ACCESS_ACK).and_then(Value::as_bool) == Some(true)
}

fn requested_scope(body: &Value) -> Result<MemberScope, Value> {
    let Some(level) = body.get("scope_level").and_then(Value::as_str) else {
        return Err(json!({
            "error": "scope_level is required",
            "valid_levels": ["worker", "group", "global"],
            "why": "an access grant is never inferred: a missing scope used to default to global (host-level access)",
        }));
    };
    let name = body.get("scope_name").and_then(Value::as_str).unwrap_or("");
    let Some(scope) = parse_member_scope(level, name) else {
        return Err(json!({
            "error": "invalid member scope",
            "scope_level": level,
            "scope_name": name,
            "valid_levels": ["global", "group", "worker"],
            "why": "group and worker scopes require a target; global must not carry one",
        }));
    };
    if scope.is_global() && !host_access_acknowledged(body) {
        return Err(host_access_refusal("this grant"));
    }
    if matches!(scope, MemberScope::Worker(ref worker) if !super::session_verbs::valid_session_name(worker))
    {
        return Err(json!({"error": "worker scope target is not a valid worker name"}));
    }
    if HeaderValue::from_str(scope.name()).is_err() || scope.name().len() > 128 {
        return Err(
            json!({"error": "scope target must be a short HTTP-safe worker or group name"}),
        );
    }
    Ok(scope)
}

/// Resolve a requested scope to the canonical value stored on the member.
/// Worker APIs accept either the registry id or display name, but every other
/// access check operates on the display/session name; canonicalizing here
/// keeps an id-shaped invite from becoming a valid grant that can see nothing.
fn resolve_scope_target(conn: &rusqlite::Connection, scope: &MemberScope) -> Option<MemberScope> {
    match scope {
        MemberScope::Global => Some(MemberScope::Global),
        MemberScope::Worker(worker) => resolved_worker_name(conn, worker).map(MemberScope::Worker),
        MemberScope::Group(group) => {
            let configured = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM group_config WHERE lower(name)=lower(?1))",
                    [group],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_or(0)
                != 0;
            (configured
                || std::fs::read_dir(super::groups::amux_home().join("sessions"))
                    .ok()
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .filter_map(|entry| {
                        entry
                            .path()
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::to_string)
                    })
                    .any(|worker| super::session_verbs::lane_groups(&worker).contains(group)))
            .then(|| MemberScope::Group(group.clone()))
        }
    }
}

#[derive(Debug, Clone)]
struct TeamAssignment {
    id: String,
    name: String,
    scope: MemberScope,
    exists: bool,
}

fn team_by_id(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<TeamAssignment>> {
    conn.query_row(
        "SELECT id,name,scope_level,scope_name FROM org_teams WHERE id=?1",
        [id],
        |row| {
            let level: String = row.get(2)?;
            let name: String = row.get(3)?;
            Ok(TeamAssignment {
                id: row.get(0)?,
                name: row.get(1)?,
                scope: parse_member_scope(&level, &name)
                    .unwrap_or(MemberScope::Worker("__invalid_team_scope__".into())),
                exists: true,
            })
        },
    )
    .optional()
}

/// The access a request asks for, as (level, name), with the same checks an invitation gets.
pub(super) fn scope_from_body(conn: &rusqlite::Connection, body: &Value) -> Result<(String, String), Value> {
    assignment_from_body(conn, body).map(|t| (t.scope.level().to_string(), t.scope.name().to_string()))
}

fn assignment_from_body(
    conn: &rusqlite::Connection,
    body: &Value,
) -> Result<TeamAssignment, Value> {
    if let Some(id) = body.get("team_id").and_then(Value::as_str).map(str::trim) {
        if id.is_empty() {
            return Err(json!({"error":"team_id must not be empty"}));
        }
        let team = team_by_id(conn, id)
            .map_err(|e| json!({"error":e.to_string()}))?
            .ok_or_else(|| json!({"error":"team not found","team_id":id}))?;
        if team.scope.is_global() && !host_access_acknowledged(body) {
            return Err(host_access_refusal(&format!("team \"{}\"", team.name)));
        }
        return Ok(team);
    }

    // Compatibility for pre-team API callers: resolve their direct scope and
    // bind it to a real team.  This keeps every accepted user team-backed
    // without making a rolling server/dashboard deployment drop old clients.
    let requested = requested_scope(body)?;
    let Some(scope) = resolve_scope_target(conn, &requested) else {
        return Err(json!({
            "error":"scope target does not exist",
            "scope_level":requested.level(),
            "scope_name":requested.name(),
        }));
    };
    let existing = conn
        .query_row(
            "SELECT id,name FROM org_teams WHERE scope_level=?1 AND scope_name=?2 \
             ORDER BY CASE WHEN id='team_global' THEN 0 ELSE 1 END,created_at,id LIMIT 1",
            rusqlite::params![scope.level(), scope.name()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|e| json!({"error":e.to_string()}))?;
    if let Some((id, name)) = existing {
        return Ok(TeamAssignment {
            id,
            name,
            scope,
            exists: true,
        });
    }
    let suffix = ulid::Ulid::new().to_string().to_lowercase();
    let label = match &scope {
        MemberScope::Global => "Everyone".to_string(),
        MemberScope::Group(name) => format!("Group: {name} ({})", &suffix[..6]),
        MemberScope::Worker(name) => format!("Worker: {name} ({})", &suffix[..6]),
    };
    Ok(TeamAssignment {
        id: format!("team_{suffix}"),
        name: label,
        scope,
        exists: false,
    })
}

fn ensure_assignment(conn: &rusqlite::Connection, team: &TeamAssignment) -> rusqlite::Result<()> {
    if !team.exists {
        conn.execute(
            "INSERT INTO org_teams (id,name,scope_level,scope_name,created_at) VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![
                team.id,
                team.name,
                team.scope.level(),
                team.scope.name(),
                chrono::Utc::now().timestamp(),
            ],
        )?;
    }
    Ok(())
}

fn invite_fingerprint(token: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(token.as_bytes()))[..12].to_string()
}

#[derive(Debug)]
struct InviteView {
    workspace: String,
    email: Option<String>,
    scope: MemberScope,
    team_name: String,
}

type InviteRow = (
    Option<String>,
    i64,
    Option<i64>,
    String,
    String,
    String,
    String,
);

#[derive(Debug)]
enum InviteLookup {
    Live(InviteView),
    Missing,
    Used,
    Expired,
}

fn lookup_invite(conn: &rusqlite::Connection, token: &str) -> rusqlite::Result<InviteLookup> {
    let row: Option<InviteRow> = conn.query_row(
        "SELECT i.email,i.expires_at,i.used_at, \
                CASE WHEN t.id IS NOT NULL THEN t.scope_level \
                     WHEN COALESCE(i.team_id,'')='' THEN i.scope_level ELSE 'worker' END, \
                CASE WHEN t.id IS NOT NULL THEN t.scope_name \
                     WHEN COALESCE(i.team_id,'')='' THEN i.scope_name ELSE '__invalid_team_scope__' END, \
                COALESCE(t.id,''),COALESCE(t.name,'') \
         FROM org_invites i LEFT JOIN org_teams t ON t.id=i.team_id WHERE i.token=?1", [token],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
    ).optional()?;
    let Some((email, expires_at, used_at, scope_level, scope_name, _team_id, team_name)) = row
    else {
        return Ok(InviteLookup::Missing);
    };
    if used_at.is_some() {
        return Ok(InviteLookup::Used);
    }
    if expires_at <= chrono::Utc::now().timestamp() {
        return Ok(InviteLookup::Expired);
    }
    let workspace = conn
        .query_row("SELECT name FROM org WHERE id='default'", [], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or_else(|| "My Workspace".to_string());
    let scope = parse_member_scope(&scope_level, &scope_name)
        .unwrap_or(MemberScope::Worker("__invalid_member_scope__".into()));
    Ok(InviteLookup::Live(InviteView {
        workspace,
        email,
        scope,
        team_name,
    }))
}

fn invite_error(status: StatusCode, title: &str, detail: &str) -> Response {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{}</style></head><body><main><div class=\"mark\">A</div><h1>{}</h1><p>{}</p></main></body></html>",
        html_escape(title), INVITE_CSS, html_escape(title), html_escape(detail),
    );
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

const INVITE_CSS: &str = r#"
*{box-sizing:border-box}body{margin:0;min-height:100vh;display:grid;place-items:center;padding:20px;
background:#0b0b0e;color:#eee;font:15px/1.5 ui-sans-serif,system-ui,-apple-system,sans-serif}
main{width:min(440px,100%);padding:32px;border:1px solid #303038;border-radius:16px;background:#15151a;
box-shadow:0 24px 80px #0008}.mark{display:grid;place-items:center;width:38px;height:38px;border-radius:10px;
background:#a78bfa;color:#0b0b0e;font-weight:800;margin-bottom:22px}h1{font-size:24px;line-height:1.2;margin:0 0 10px}
p{color:#aaa;margin:0 0 22px}label{display:block;color:#bbb;font-size:13px;margin:14px 0 6px}
input{width:100%;padding:11px 12px;border:1px solid #3b3b45;border-radius:8px;background:#0d0d11;color:#eee;font:inherit}
input:focus{outline:2px solid #a78bfa55;border-color:#a78bfa}button{width:100%;margin-top:22px;padding:12px;
border:0;border-radius:8px;background:#a78bfa;color:#0b0b0e;font:700 15px inherit;cursor:pointer}.note{font-size:12px;color:#777;margin-top:14px}
"#;

/// Public invite landing page. Tokens never appear in logs; rejected links use
/// a short one-way fingerprint so a sweep can group repeated failures without
/// turning the log into a credential store.
async fn invite_page(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let token_read = token.clone();
    let store = state.store.clone();
    let found = tokio::task::spawn_blocking(move || -> anyhow::Result<InviteLookup> {
        let conn = store.read()?;
        Ok(lookup_invite(&conn, &token_read)?)
    })
    .await;
    match found {
        Ok(Ok(InviteLookup::Live(invite))) => {
            let email = invite.email.as_deref().unwrap_or("");
            let readonly = if invite.email.is_some() {
                " readonly"
            } else {
                ""
            };
            let access = if invite.scope.is_global() {
                "the whole workspace".to_string()
            } else {
                format!("{} {}", invite.scope.level(), invite.scope.name())
            };
            let body = format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Join {workspace}</title><style>{css}</style></head><body><main><div class=\"mark\">A</div><h1>Join {workspace}</h1><p>You were invited to the <strong>{team}</strong> team with access to <strong>{access}</strong>.</p><form method=\"post\"><label for=\"email\">Email</label><input id=\"email\" name=\"email\" type=\"email\" maxlength=\"254\" required autocomplete=\"email\" value=\"{email}\"{readonly}><label for=\"name\">Name</label><input id=\"name\" name=\"name\" maxlength=\"80\" autocomplete=\"name\" placeholder=\"How teammates will see you\"><button type=\"submit\">Join workspace</button></form><div class=\"note\">This signs this browser into this local Amux instance. Access follows the team’s scope.</div></main></body></html>",
                workspace = html_escape(&invite.workspace), css = INVITE_CSS, email = html_escape(email), access = html_escape(&access), team = html_escape(if invite.team_name.is_empty() { "Legacy access" } else { &invite.team_name }),
            );
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                body,
            )
                .into_response()
        }
        Ok(Ok(InviteLookup::Missing)) => {
            tracing::warn!(target: "amux::local_invite", verdict = "rejected", reason = "missing", invite = %invite_fingerprint(&token), "local invite rejected");
            invite_error(
                StatusCode::GONE,
                "Invite not found",
                "Ask the workspace owner for a new link.",
            )
        }
        Ok(Ok(InviteLookup::Used)) => {
            tracing::warn!(target: "amux::local_invite", verdict = "rejected", reason = "used", invite = %invite_fingerprint(&token), "local invite rejected");
            invite_error(
                StatusCode::GONE,
                "Invite already used",
                "Ask the workspace owner for a new link.",
            )
        }
        Ok(Ok(InviteLookup::Expired)) => {
            tracing::warn!(target: "amux::local_invite", verdict = "rejected", reason = "expired", invite = %invite_fingerprint(&token), "local invite rejected");
            invite_error(
                StatusCode::GONE,
                "Invite expired",
                "Ask the workspace owner for a new link.",
            )
        }
        Ok(Err(e)) => {
            tracing::warn!(target: "amux::local_invite", verdict = "landing_failed", error = %e, "local invite landing failed");
            internal(e)
        }
        Err(e) => {
            tracing::warn!(target: "amux::local_invite", verdict = "landing_failed", error = %e, "local invite landing task failed");
            internal(e)
        }
    }
}

#[derive(Debug, Deserialize)]
struct InviteAcceptForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug)]
enum AcceptOutcome {
    Accepted { member_id: String, email: String },
    Missing,
    Used,
    Expired,
    EmailMismatch,
    AlreadyMember,
}

async fn accept_invite(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Form(form): Form<InviteAcceptForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    let name: String = form.name.trim().chars().take(80).collect();
    if !valid_email(&email) {
        tracing::warn!(target: "amux::local_invite", verdict = "rejected", reason = "invalid_email", invite = %invite_fingerprint(&token), "local invite rejected");
        return invite_error(
            StatusCode::BAD_REQUEST,
            "Valid email required",
            "Enter the email address you want teammates to see.",
        );
    }
    let member_id_candidate = ulid::Ulid::new().to_string().to_lowercase();
    let token_w = token.clone();
    let email_w = email.clone();
    let name_w = name.clone();
    let outcome: Arc<Mutex<Option<AcceptOutcome>>> = Arc::new(Mutex::new(None));
    let outcome_w = outcome.clone();
    let write = state.store.write_async(move |conn| {
        let now = chrono::Utc::now().timestamp();
        let row: Option<InviteRow> = conn.query_row(
            "SELECT i.email,i.expires_at,i.used_at, \
                    CASE WHEN t.id IS NOT NULL THEN t.scope_level \
                         WHEN COALESCE(i.team_id,'')='' THEN i.scope_level ELSE 'worker' END, \
                    CASE WHEN t.id IS NOT NULL THEN t.scope_name \
                         WHEN COALESCE(i.team_id,'')='' THEN i.scope_name ELSE '__invalid_team_scope__' END, \
                    COALESCE(t.id,''),COALESCE(t.name,'') \
             FROM org_invites i LEFT JOIN org_teams t ON t.id=i.team_id WHERE i.token=?1", [&token_w],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
        ).optional()?;
        let Some((bound_email, expires_at, used_at, scope_level, scope_name, team_id, _team_name)) = row else {
            *outcome_w.lock().expect("accept outcome") = Some(AcceptOutcome::Missing);
            return Ok(WriteOutcome { applied: false, events: vec![] });
        };
        if used_at.is_some() {
            *outcome_w.lock().expect("accept outcome") = Some(AcceptOutcome::Used);
            return Ok(WriteOutcome { applied: false, events: vec![] });
        }
        if expires_at <= now {
            *outcome_w.lock().expect("accept outcome") = Some(AcceptOutcome::Expired);
            return Ok(WriteOutcome { applied: false, events: vec![] });
        }
        if bound_email.as_deref().is_some_and(|bound| bound != email_w) {
            *outcome_w.lock().expect("accept outcome") = Some(AcceptOutcome::EmailMismatch);
            return Ok(WriteOutcome { applied: false, events: vec![] });
        }
        let scope = parse_member_scope(&scope_level, &scope_name)
            .unwrap_or(MemberScope::Worker("__invalid_member_scope__".into()));
        let existing: Option<String> = conn.query_row(
            "SELECT id FROM org_members WHERE email=?1", [&email_w], |row| row.get(0),
        ).optional()?;
        let (member_id, created) = match existing {
            Some(id) => {
                // SECURITY (uc.surf report, 2026-12-24): an UNBOUND (open) invite
                // must never attach to an existing member row chosen by the
                // caller's own email. Only an invite the owner bound to this exact
                // email (verified above) may update an existing identity. Without
                // this guard, an open link plus a known member's email updates that
                // row in place and returns an amux_member cookie for it with `role`
                // preserved, so an open global invite plus an admin's email mints an
                // admin session. Refuse and consume nothing.
                if bound_email.is_none() {
                    *outcome_w.lock().expect("accept outcome") = Some(AcceptOutcome::AlreadyMember);
                    return Ok(WriteOutcome { applied: false, events: vec![] });
                }
                conn.execute(
                    "UPDATE org_members SET name=CASE WHEN ?1='' THEN name ELSE ?1 END, \
                     scope_level=?2, scope_name=?3, team_id=?4 WHERE id=?5",
                    rusqlite::params![name_w, scope.level(), scope.name(), team_id, id],
                )?;
                (id, false)
            }
            None => {
                let display_name = if name_w.is_empty() {
                    email_w.split('@').next().unwrap_or(&email_w).to_string()
                } else { name_w.clone() };
                conn.execute(
                    "INSERT INTO org_members (id,email,name,role,joined_at,scope_level,scope_name,team_id) \
                     VALUES (?1,?2,?3,'member',?4,?5,?6,?7)",
                    rusqlite::params![member_id_candidate, email_w, display_name, now, scope.level(), scope.name(), team_id],
                )?;
                (member_id_candidate, true)
            }
        };
        conn.execute("UPDATE org_invites SET used_at=?1, used_by=?2 WHERE token=?3",
            rusqlite::params![now, member_id, token_w])?;
        let mut events = vec![ev("org_invite", &token_w, MutationKind::Updated)];
        events.push(ev("org_member", &member_id,
            if created { MutationKind::Created } else { MutationKind::Updated }));
        *outcome_w.lock().expect("accept outcome") = Some(AcceptOutcome::Accepted {
            member_id, email: email_w,
        });
        Ok(WriteOutcome { applied: true, events })
    }).await;
    if let Err(e) = write {
        tracing::warn!(target: "amux::local_invite", verdict = "accept_failed", error = %e, "local invite acceptance write failed");
        return internal(e);
    }
    let verdict = outcome.lock().expect("accept outcome").take();
    match verdict {
        Some(AcceptOutcome::Accepted { member_id, email }) => {
            tracing::info!(target: "amux::local_invite", verdict = "accepted", member_id = %member_id, email = %email, "local invite accepted");
            let cookie = format!(
                "{MEMBER_COOKIE}={token}; Path=/; Max-Age=31536000; HttpOnly; Secure; SameSite=Lax"
            );
            (
                StatusCode::SEE_OTHER,
                [
                    (header::LOCATION, "/"),
                    (header::SET_COOKIE, cookie.as_str()),
                ],
                "",
            )
                .into_response()
        }
        Some(AcceptOutcome::Missing) => invite_error(
            StatusCode::GONE,
            "Invite not found",
            "Ask the workspace owner for a new link.",
        ),
        Some(AcceptOutcome::Used) => invite_error(
            StatusCode::GONE,
            "Invite already used",
            "Ask the workspace owner for a new link.",
        ),
        Some(AcceptOutcome::Expired) => invite_error(
            StatusCode::GONE,
            "Invite expired",
            "Ask the workspace owner for a new link.",
        ),
        Some(AcceptOutcome::EmailMismatch) => {
            tracing::warn!(target: "amux::local_invite", verdict = "rejected", reason = "email_mismatch", invite = %invite_fingerprint(&token), "local invite rejected");
            invite_error(
                StatusCode::FORBIDDEN,
                "Different email required",
                "This invitation is tied to another email address.",
            )
        }
        Some(AcceptOutcome::AlreadyMember) => {
            tracing::warn!(target: "amux::local_invite", verdict = "rejected", reason = "already_member", measured = true, n_considered = 1, invite = %invite_fingerprint(&token), "open invite refused: the email is already a member (would otherwise claim that identity)");
            invite_error(
                StatusCode::CONFLICT,
                "Already a member",
                "This email already belongs to the workspace. Sign in instead of using an invite link.",
            )
        }
        None => internal("invite acceptance completed without a verdict"),
    }
}

// ---- GET /api/org ---------------------------------------------------------

pub async fn get_org(State(state): State<AppState>) -> Response {
    let slot: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let slot_w = slot.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let created = ensure_org(conn)?;
            let mut org = query_rows_json(conn, "SELECT * FROM org WHERE id='default'", &[])?
                .pop()
                .unwrap_or_else(|| json!({}));
            let members: i64 =
                conn.query_row("SELECT COUNT(*) FROM org_members", [], |r| r.get(0))?;
            let now = chrono::Utc::now().timestamp();
            let invites: i64 = conn.query_row(
                "SELECT COUNT(*) FROM org_invites WHERE used_at IS NULL AND expires_at > ?1",
                [now],
                |r| r.get(0),
            )?;
            org["member_count"] = json!(members);
            org["invite_count"] = json!(invites);
            *slot_w.lock().expect("slot") = Some(org);
            let events = if created {
                vec![ev("org", "default", MutationKind::Created)]
            } else {
                vec![]
            };
            Ok(WriteOutcome {
                applied: created,
                events,
            })
        })
        .await;
    match write {
        Ok(_) => {
            let org = slot
                .lock()
                .expect("slot")
                .take()
                .unwrap_or_else(|| json!({}));
            Json(org).into_response()
        }
        Err(e) => internal(e),
    }
}

// ---- PATCH /api/org -------------------------------------------------------

pub async fn patch_org(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    // Python: body.get("name", "").strip()[:80] — char truncation.
    let name: String = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "name required" }));
    }
    let name_w = name.clone();
    let write = state
        .store
        .write_async(move |conn| {
            ensure_org(conn)?;
            conn.execute("UPDATE org SET name=?1 WHERE id='default'", [&name_w])?;
            Ok(WriteOutcome {
                applied: true,
                events: vec![ev("org", "default", MutationKind::Updated)],
            })
        })
        .await;
    match write {
        Ok(_) => Json(json!({ "ok": true, "name": name })).into_response(),
        Err(e) => internal(e),
    }
}

// ---- GET /api/org/members -------------------------------------------------

pub async fn list_members(State(state): State<AppState>) -> Response {
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        let conn = store.read()?;
        Ok(query_rows_json(
            &conn,
            "SELECT m.id,m.email,m.name,m.role,m.joined_at, \
                    COALESCE(t.scope_level,m.scope_level) AS scope_level, \
                    COALESCE(t.scope_name,m.scope_name) AS scope_name, \
                    COALESCE(t.id,'') AS team_id, COALESCE(t.name,'Legacy access') AS team_name \
             FROM org_members m LEFT JOIN org_teams t ON t.id=m.team_id ORDER BY m.joined_at",
            &[],
        )?)
    })
    .await;
    match joined {
        Ok(Ok(rows)) => Json(Value::Array(rows)).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e),
    }
}

// ---- PATCH /api/org/members/{id} -----------------------------------------

pub async fn patch_member(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    // {"role": "admin" | "member" | "auditor"}: the host owner makes a member an
    // admin or an auditor (read-only, governance PR 19) or takes it back. Org routes refuse members (authorize_local_member_request),
    // so only the owner reaches this.
    if let Some(role) = body.get("role") {
        let Some(role) = role.as_str().filter(|r| matches!(*r, "admin" | "member" | "auditor")).map(str::to_string) else {
            return err(StatusCode::BAD_REQUEST, json!({"error": "role is \"admin\", \"member\" or \"auditor\""}));
        };
        let (id_w, role_w) = (id.clone(), role.clone());
        let write = state
            .store
            .write_async(move |conn| {
                let n = conn.execute("UPDATE org_members SET role=?1 WHERE id=?2", rusqlite::params![role_w, id_w])?;
                Ok(WriteOutcome {
                    applied: n > 0,
                    events: (n > 0).then(|| ev("org_member", &id_w, MutationKind::Updated)).into_iter().collect(),
                })
            })
            .await;
        return match write {
            Ok(outcome) if outcome.applied => {
                tracing::warn!(member = %id, role = %role, measured = true, n_considered = 1,
                    verdict = "org_member_role_set", "a member's role changed (admin manages the vault)");
                Json(json!({"ok": true, "id": id, "role": role})).into_response()
            }
            Ok(_) => err(StatusCode::NOT_FOUND, json!({"error": "member not found"})),
            Err(e) => internal(e),
        };
    }
    let conn = match state.store.read() {
        Ok(conn) => conn,
        Err(e) => return internal(e),
    };
    let team = match assignment_from_body(&conn, &body) {
        Ok(team) => team,
        Err(body) => return err(StatusCode::BAD_REQUEST, body),
    };
    drop(conn);
    let id_w = id.clone();
    let team_w = team.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM org_members WHERE id=?1)",
                [&id_w],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            }
            ensure_assignment(conn, &team_w)?;
            let n = conn.execute(
                "UPDATE org_members SET team_id=?1,scope_level=?2,scope_name=?3 WHERE id=?4",
                rusqlite::params![team_w.id, team_w.scope.level(), team_w.scope.name(), id_w],
            )?;
            Ok(WriteOutcome {
                applied: n > 0,
                events: (n > 0)
                    .then(|| ev("org_member", &id_w, MutationKind::Updated))
                    .into_iter()
                    .collect(),
            })
        })
        .await;
    match write {
        Ok(outcome) if outcome.applied => Json(json!({
            "ok": true,
            "id": id,
            "team_id": team.id,
            "team_name": team.name,
            "scope_level": team.scope.level(),
            "scope_name": team.scope.name(),
        }))
        .into_response(),
        Ok(_) => err(StatusCode::NOT_FOUND, json!({"error": "member not found"})),
        Err(e) => internal(e),
    }
}

// ---- DELETE /api/org/members/{id} -----------------------------------------

pub async fn delete_member(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let id_w = id.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("DELETE FROM org_members WHERE id=?1", [&id_w])?;
            let events = if n > 0 {
                vec![ev("org_member", &id_w, MutationKind::Deleted)]
            } else {
                vec![]
            };
            Ok(WriteOutcome {
                applied: n > 0,
                events,
            })
        })
        .await;
    match write {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

// ---- /api/org/teams ------------------------------------------------------

pub async fn list_teams(State(state): State<AppState>) -> Response {
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        let conn = store.read()?;
        Ok(query_rows_json(
            &conn,
            "SELECT t.id,t.name,t.scope_level,t.scope_name,t.created_at, \
                    COUNT(DISTINCT m.id) AS member_count, \
                    COUNT(DISTINCT CASE WHEN i.used_at IS NULL AND i.expires_at>?1 THEN i.token END) AS pending_invite_count \
             FROM org_teams t \
             LEFT JOIN org_members m ON m.team_id=t.id \
             LEFT JOIN org_invites i ON i.team_id=t.id \
             GROUP BY t.id \
             ORDER BY CASE WHEN t.id='team_global' THEN 0 ELSE 1 END,lower(t.name)",
            &[&chrono::Utc::now().timestamp()],
        )?)
    })
    .await;
    match joined {
        Ok(Ok(rows)) => Json(Value::Array(rows)).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e),
    }
}

fn team_definition(
    conn: &rusqlite::Connection,
    body: &Value,
) -> Result<(String, MemberScope), Value> {
    let name: String = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect();
    if name.is_empty() {
        return Err(json!({"error":"team name required"}));
    }
    let requested = requested_scope(body)?;
    let Some(scope) = resolve_scope_target(conn, &requested) else {
        return Err(json!({
            "error":"scope target does not exist",
            "scope_level":requested.level(),
            "scope_name":requested.name(),
        }));
    };
    Ok((name, scope))
}

pub async fn create_team(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let conn = match state.store.read() {
        Ok(conn) => conn,
        Err(e) => return internal(e),
    };
    let (name, scope) = match team_definition(&conn, &body) {
        Ok(value) => value,
        Err(body) => return err(StatusCode::BAD_REQUEST, body),
    };
    drop(conn);
    let id = format!("team_{}", ulid::Ulid::new().to_string().to_lowercase());
    let id_w = id.clone();
    let name_w = name.clone();
    let level = scope.level().to_string();
    let target = scope.name().to_string();
    let write = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO org_teams (id,name,scope_level,scope_name,created_at) VALUES (?1,?2,?3,?4,?5)",
                rusqlite::params![id_w,name_w,level,target,chrono::Utc::now().timestamp()],
            )?;
            Ok(WriteOutcome {
                applied: true,
                events: vec![ev("org_team", &id_w, MutationKind::Created)],
            })
        })
        .await;
    match write {
        Ok(_) => {
            tracing::info!(target:"amux::local_invite", verdict="team_created", team_id=%id,
                scope_level=scope.level(), scope_name=scope.name(), "workspace team created");
            (
                StatusCode::CREATED,
                Json(json!({
                    "id":id,"name":name,"scope_level":scope.level(),"scope_name":scope.name(),
                    "member_count":0,"pending_invite_count":0,
                })),
            )
                .into_response()
        }
        Err(e)
            if e.to_string()
                .contains("UNIQUE constraint failed: org_teams.name") =>
        {
            err(
                StatusCode::CONFLICT,
                json!({"error":"team name already exists"}),
            )
        }
        Err(e) => internal(e),
    }
}

pub async fn patch_team(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if id == "team_global" {
        return err(
            StatusCode::CONFLICT,
            json!({"error":"the Everyone team must remain global"}),
        );
    }
    let conn = match state.store.read() {
        Ok(conn) => conn,
        Err(e) => return internal(e),
    };
    // Editing a team that is ALREADY Global grants nothing new; only a change
    // to Global needs the host-access acknowledgment.
    let mut body = body;
    if team_by_id(&conn, &id).ok().flatten().is_some_and(|t| t.scope.is_global()) {
        if let Some(m) = body.as_object_mut() {
            m.entry(HOST_ACCESS_ACK).or_insert(json!(true));
        }
    }
    let (name, scope) = match team_definition(&conn, &body) {
        Ok(value) => value,
        Err(body) => return err(StatusCode::BAD_REQUEST, body),
    };
    drop(conn);
    let id_w = id.clone();
    let name_w = name.clone();
    let level = scope.level().to_string();
    let target = scope.name().to_string();
    let write = state
        .store
        .write_async(move |conn| {
            let n = conn.execute(
                "UPDATE org_teams SET name=?1,scope_level=?2,scope_name=?3 WHERE id=?4",
                rusqlite::params![name_w, level, target, id_w],
            )?;
            if n > 0 {
                // Keep the 0059 columns coherent for rolling binaries and
                // forensic exports; current authorization reads the team.
                conn.execute(
                    "UPDATE org_members SET scope_level=?1,scope_name=?2 WHERE team_id=?3",
                    rusqlite::params![level, target, id_w],
                )?;
                conn.execute(
                    "UPDATE org_invites SET scope_level=?1,scope_name=?2 WHERE team_id=?3",
                    rusqlite::params![level, target, id_w],
                )?;
            }
            Ok(WriteOutcome {
                applied: n > 0,
                events: (n > 0)
                    .then(|| ev("org_team", &id_w, MutationKind::Updated))
                    .into_iter()
                    .collect(),
            })
        })
        .await;
    match write {
        Ok(outcome) if outcome.applied => Json(json!({
            "ok":true,"id":id,"name":name,"scope_level":scope.level(),"scope_name":scope.name(),
        }))
        .into_response(),
        Ok(_) => err(StatusCode::NOT_FOUND, json!({"error":"team not found"})),
        Err(e)
            if e.to_string()
                .contains("UNIQUE constraint failed: org_teams.name") =>
        {
            err(
                StatusCode::CONFLICT,
                json!({"error":"team name already exists"}),
            )
        }
        Err(e) => internal(e),
    }
}

pub async fn delete_team(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if id == "team_global" {
        return err(
            StatusCode::CONFLICT,
            json!({"error":"the Everyone team cannot be deleted"}),
        );
    }
    let id_w = id.clone();
    let verdict: Arc<Mutex<Option<&'static str>>> = Arc::new(Mutex::new(None));
    let verdict_w = verdict.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let references: i64 = conn.query_row(
                "SELECT (SELECT COUNT(*) FROM org_members WHERE team_id=?1) + \
                        (SELECT COUNT(*) FROM org_invites WHERE team_id=?1 AND used_at IS NULL AND expires_at>?2)",
                rusqlite::params![id_w, chrono::Utc::now().timestamp()],
                |row| row.get(0),
            )?;
            if references > 0 {
                *verdict_w.lock().expect("team delete verdict") = Some("in_use");
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            let n = conn.execute("DELETE FROM org_teams WHERE id=?1", [&id_w])?;
            *verdict_w.lock().expect("team delete verdict") = Some(if n > 0 { "deleted" } else { "missing" });
            Ok(WriteOutcome {
                applied: n > 0,
                events: (n > 0).then(|| ev("org_team", &id_w, MutationKind::Deleted)).into_iter().collect(),
            })
        })
        .await;
    if let Err(e) = write {
        return internal(e);
    }
    let result = match *verdict.lock().expect("team delete verdict") {
        Some("deleted") => Json(json!({"ok":true})).into_response(),
        Some("in_use") => err(
            StatusCode::CONFLICT,
            json!({
                "error":"move members and revoke pending invites before deleting this team"
            }),
        ),
        _ => err(StatusCode::NOT_FOUND, json!({"error":"team not found"})),
    };
    result
}

// ---- GET /api/org/invites -------------------------------------------------

pub async fn list_invites(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let base = base_url(&headers, &uri);
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        let conn = store.read()?;
        let now = chrono::Utc::now().timestamp();
        let mut rows = query_rows_json(
            &conn,
            "SELECT i.token,i.email,i.created_at,i.expires_at,i.used_at,i.used_by, \
                    COALESCE(t.scope_level,i.scope_level) AS scope_level, \
                    COALESCE(t.scope_name,i.scope_name) AS scope_name, \
                    COALESCE(t.id,'') AS team_id,COALESCE(t.name,'Legacy access') AS team_name \
             FROM org_invites i LEFT JOIN org_teams t ON t.id=i.team_id \
             WHERE i.used_at IS NULL AND i.expires_at > ?1 ORDER BY i.created_at DESC",
            &[&now],
        )?;
        for r in &mut rows {
            let tok = r
                .get("token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            r["url"] = json!(format!("{base}/invite/{tok}"));
        }
        Ok(rows)
    })
    .await;
    match joined {
        Ok(Ok(rows)) => Json(Value::Array(rows)).into_response(),
        Ok(Err(e)) => internal(e),
        Err(e) => internal(e),
    }
}

// ---- POST /api/org/invites ------------------------------------------------

pub async fn create_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    // Python: `body.get("email", "").strip().lower() or None`.
    let email: Option<String> = body
        .get("email")
        .and_then(Value::as_str)
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty());
    if email.as_deref().is_some_and(|value| !valid_email(value)) {
        tracing::warn!(target: "amux::local_invite", verdict = "create_rejected", reason = "invalid_email", "local invite creation rejected");
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "valid email required" }),
        );
    }
    let conn = match state.store.read() {
        Ok(conn) => conn,
        Err(e) => return internal(e),
    };
    let team = match assignment_from_body(&conn, &body) {
        Ok(team) => team,
        Err(body) => return err(StatusCode::BAD_REQUEST, body),
    };
    drop(conn);
    let token = token_urlsafe(24);
    let now = chrono::Utc::now().timestamp();
    let expires = now + 7 * 86400;
    let token_w = token.clone();
    let email_w = email.clone();
    let team_w = team.clone();
    let write = state
        .store
        .write_async(move |conn| {
            ensure_assignment(conn, &team_w)?;
            conn.execute(
                "INSERT INTO org_invites \
                 (token,email,created_at,expires_at,scope_level,scope_name,team_id) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                rusqlite::params![
                    token_w,
                    email_w,
                    now,
                    expires,
                    team_w.scope.level(),
                    team_w.scope.name(),
                    team_w.id
                ],
            )?;
            Ok(WriteOutcome {
                applied: true,
                events: vec![ev("org_invite", &token_w, MutationKind::Created)],
            })
        })
        .await;
    match write {
        Ok(_) => {
            tracing::info!(target: "amux::local_invite", verdict = "created",
                bound_email = email.as_deref().unwrap_or("open"), expires_at = expires,
                team_id=%team.id, scope_level = team.scope.level(), scope_name = team.scope.name(),
                "local invite created");
            let url = format!("{}/invite/{token}", base_url(&headers, &uri));
            (
                StatusCode::CREATED,
                Json(json!({
                    "token": token,
                    "url": url,
                    "expires_at": expires,
                    "team_id":team.id,
                    "team_name":team.name,
                    "scope_level": team.scope.level(),
                    "scope_name": team.scope.name(),
                })),
            )
                .into_response()
        }
        Err(e) => internal(e),
    }
}

// ---- DELETE /api/org/invites/{token} --------------------------------------

pub async fn delete_invite(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let tok_w = token.clone();
    let write = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("DELETE FROM org_invites WHERE token=?1", [&tok_w])?;
            let events = if n > 0 {
                vec![ev("org_invite", &tok_w, MutationKind::Deleted)]
            } else {
                vec![]
            };
            Ok(WriteOutcome {
                applied: n > 0,
                events,
            })
        })
        .await;
    match write {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => internal(e),
    }
}

// ---------------------------------------------------------------------------
// Tests — temp-DB stores; Python-shaped rows round-trip column by column.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Store;
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request};
    use tower::ServiceExt;

    fn app() -> (axum::Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("org-api-test.db")).unwrap();
        let state = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let router = Router::new().nest("/api/org", routes()).with_state(state);
        (router, dir)
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, v)
    }

    fn full_app() -> (axum::Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("org-full-test.db")).unwrap();
        let state = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: Some("owner-token".into()),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (crate::api::router(state), dir)
    }

    async fn raw_send(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, String) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    #[tokio::test]
    async fn get_lazily_creates_the_default_org() {
        let (app, dir) = app();
        let (st, v) = send(&app, "GET", "/api/org", None, &[]).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["id"], json!("default"));
        assert_eq!(v["name"], json!("My Workspace"));
        assert_eq!(v["member_count"], json!(0));
        assert_eq!(v["invite_count"], json!(0));
        assert!(v["created_at"].as_i64().unwrap() > 0);
        // The row is persisted, not synthesized per-request.
        let conn = rusqlite::Connection::open(dir.path().join("org-api-test.db")).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM org WHERE id='default'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn patch_renames_with_python_validation_and_80_char_cap() {
        let (app, _dir) = app();
        let (st, e) = send(
            &app,
            "PATCH",
            "/api/org",
            Some(json!({ "name": "  " })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(e["error"], json!("name required"));

        let long = "x".repeat(100);
        let (st, r) = send(
            &app,
            "PATCH",
            "/api/org",
            Some(json!({ "name": long })),
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(r["ok"], json!(true));
        assert_eq!(r["name"].as_str().unwrap().len(), 80);
        let (_, v) = send(&app, "GET", "/api/org", None, &[]).await;
        assert_eq!(v["name"].as_str().unwrap().len(), 80);
    }

    #[tokio::test]
    async fn python_shaped_member_and_invite_rows_round_trip() {
        let (app, dir) = app();
        {
            // Rows exactly as the Python server writes them.
            let conn = rusqlite::Connection::open(dir.path().join("org-api-test.db")).unwrap();
            conn.execute(
                "INSERT INTO org (id, name, created_at) VALUES ('default','Mixpeek HQ',1753000000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO org_members (id, email, name, role, joined_at) \
                 VALUES ('tok_member_0001','a@x.co',NULL,'member',1753000100)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO org_members (id, email, name, role, joined_at) \
                 VALUES ('tok_member_0002','b@x.co','Bee','admin',1753000050)",
                [],
            )
            .unwrap();
            let now = chrono::Utc::now().timestamp();
            conn.execute(
                "INSERT INTO org_invites (token, email, created_at, expires_at) \
                 VALUES ('livetokenlivetokenlivetoken00001','c@x.co',?1,?2)",
                rusqlite::params![now, now + 86400],
            )
            .unwrap();
            // Used and expired invites must be hidden from the list.
            conn.execute(
                "INSERT INTO org_invites (token, email, created_at, expires_at, used_at, used_by) \
                 VALUES ('usedtoken0000000000000000000000x',NULL,?1,?2,?1,'d@x.co')",
                rusqlite::params![now, now + 86400],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO org_invites (token, email, created_at, expires_at) \
                 VALUES ('expiredtoken00000000000000000000',NULL,?1,?2)",
                rusqlite::params![now - 86400 * 8, now - 60],
            )
            .unwrap();
        }

        // GET /api/org counts members + only-live invites.
        let (_, org) = send(&app, "GET", "/api/org", None, &[]).await;
        assert_eq!(org["name"], json!("Mixpeek HQ"));
        assert_eq!(org["created_at"], json!(1753000000));
        assert_eq!(org["member_count"], json!(2));
        assert_eq!(org["invite_count"], json!(1));

        // Members: joined_at ASC ordering, exact Python projection.
        let (st, m) = send(&app, "GET", "/api/org/members", None, &[]).await;
        assert_eq!(st, StatusCode::OK);
        let arr = m.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], json!("tok_member_0002"));
        assert_eq!(arr[0]["name"], json!("Bee"));
        assert_eq!(arr[0]["role"], json!("admin"));
        assert_eq!(arr[0]["joined_at"], json!(1753000050));
        assert_eq!(arr[1]["id"], json!("tok_member_0001"));
        assert_eq!(arr[1]["name"], Value::Null);

        // Invites: live row only, URL built from Host + X-Forwarded-Proto.
        let (st, inv) = send(
            &app,
            "GET",
            "/api/org/invites",
            None,
            &[("Host", "cloud.amux.io"), ("X-Forwarded-Proto", "https")],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let arr = inv.as_array().unwrap();
        assert_eq!(arr.len(), 1, "{inv}");
        assert_eq!(arr[0]["token"], json!("livetokenlivetokenlivetoken00001"));
        assert_eq!(arr[0]["email"], json!("c@x.co"));
        assert_eq!(arr[0]["used_at"], Value::Null);
        assert_eq!(
            arr[0]["url"],
            json!("https://cloud.amux.io/invite/livetokenlivetokenlivetoken00001")
        );

        // A real browser reaches the TLS listener over HTTP/2. In that
        // protocol there is no Host header: :authority and :scheme are
        // surfaced on the request URI. This is the actual Tailscale shape,
        // and the invite must remain usable from another node instead of
        // silently falling back to http://localhost.
        let (st, h2) = send(
            &app,
            "GET",
            "https://desktop.tailnet-example.ts.net:8824/api/org/invites",
            None,
            &[],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{h2}");
        assert_eq!(
            h2[0]["url"],
            json!("https://desktop.tailnet-example.ts.net:8824/invite/livetokenlivetokenlivetoken00001")
        );

        // Default host/scheme when the headers are absent.
        let (_, inv2) = send(&app, "GET", "/api/org/invites", None, &[]).await;
        let url = inv2[0]["url"].as_str().unwrap();
        // Derived, not literal: the fallback follows this server's own port,
        // so hardcoding one here would pin the test to a deployment.
        let want = format!(
            "https://localhost:{}/invite/",
            crate::config::canonical_port()
        );
        assert!(url.starts_with(&want), "{url} should start with {want}");
    }

    // AMUX-5334, private report 2026-09-19: the default invite granted host
    // filesystem access. No grant is inferred, and Global needs an explicit ack.
    #[tokio::test]
    async fn global_scope_is_never_a_default_and_needs_an_explicit_host_access_ack() {
        let (app, _dir) = app();
        let post = |body: Value| send(&app, "POST", "/api/org/invites", Some(body), &[]);
        // The reported path: no scope at all.
        let (st, r) = post(json!({"email": "contractor@example.com"})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{r}");
        assert_eq!(r["error"], "scope_level is required");
        // Global without the acknowledgment, directly or through the Everyone team.
        let (st, r) = post(json!({"email": "c@example.com", "scope_level": "global"})).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("global_scope_requires_host_access_ack")), "{r}");
        let (st, r) = post(json!({"email": "c@example.com", "team_id": "team_global"})).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("global_scope_requires_host_access_ack")), "{r}");
        // A team cannot be made Global without it either.
        let (st, r) = send(&app, "POST", "/api/org/teams", Some(json!({"name": "Ops", "scope_level": "global", "scope_name": ""})), &[]).await;
        assert_eq!((st, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("global_scope_requires_host_access_ack")), "{r}");
        // An explicit grant still works, and says what it is.
        let (st, r) = post(json!({"email": "c@example.com", "team_id": "team_global", "grant_host_access": true})).await;
        assert_eq!(st, StatusCode::CREATED, "{r}");
        assert_eq!(r["scope_level"], "global");
    }

    #[tokio::test]
    async fn create_invite_mints_python_shaped_token_and_expiry() {
        let (app, dir) = app();
        let before = chrono::Utc::now().timestamp();
        let (st, r) = send(
            &app,
            "POST",
            "/api/org/invites",
            Some(json!({ "email": "  NewHire@X.Co ", "scope_level": "global", "grant_host_access": true })),
            &[("Host", "myhost:9"), ("X-Forwarded-Proto", "https")],
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{r}");
        let token = r["token"].as_str().unwrap();
        // token_urlsafe(24) shape: 32 urlsafe chars, no padding.
        assert_eq!(token.len(), 32, "{token}");
        assert!(token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_eq!(r["url"], json!(format!("https://myhost:9/invite/{token}")));
        let exp = r["expires_at"].as_i64().unwrap();
        assert!(
            exp >= before + 7 * 86400 && exp <= before + 7 * 86400 + 60,
            "{exp}"
        );

        // Stored row: email lowercased; empty email stores NULL.
        let conn = rusqlite::Connection::open(dir.path().join("org-api-test.db")).unwrap();
        let email: Option<String> = conn
            .query_row(
                "SELECT email FROM org_invites WHERE token=?1",
                [token],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(email.as_deref(), Some("newhire@x.co"));
        let (st, r2) = send(&app, "POST", "/api/org/invites", Some(json!({"scope_level": "global", "grant_host_access": true})), &[]).await;
        assert_eq!(st, StatusCode::CREATED);
        let email2: Option<String> = conn
            .query_row(
                "SELECT email FROM org_invites WHERE token=?1",
                [r2["token"].as_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(email2, None);
    }

    #[tokio::test]
    async fn only_the_owner_administers_the_organization() {
        use crate::api::human_proof::test_override;
        let (app, _dir) = app();
        let worker = [("x-amux-session", "some-worker")];
        let (st, _) = send(&app, "POST", "/api/org/invites", Some(json!({"scope_level": "global", "grant_host_access": true})), &worker).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a worker mints no invite");
        let (st, _) = send(&app, "DELETE", "/api/org/members/mem1", None, &worker).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a worker removes no member");
        let (st, _) = send(&app, "GET", "/api/org/invites", None, &worker).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a worker reads no invite token");
        let (st, _) = send(&app, "GET", "/api/org/members", None, &worker).await;
        assert_eq!(st, StatusCode::OK, "the member list carries no secret");
        // Once an owner credential exists, a headerless caller must prove it is the owner.
        let _g = test_override::set(crate::api::worker_identity::Mode::Enforce, true);
        let (st, _) = send(&app, "POST", "/api/org/invites", Some(json!({"scope_level": "global"})), &[]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "no proof, no invite");
        let (st, _) = send(&app, "POST", "/api/org/invites", Some(json!({"scope_level": "global", "grant_host_access": true})),
            &[(crate::api::human_proof::OWNER_PROOF_HEADER, "1")]).await;
        assert_eq!(st, StatusCode::CREATED, "the proven owner still invites");
    }

    #[tokio::test]
    async fn deletes_answer_ok_and_remove_rows() {
        let (app, dir) = app();
        {
            let conn = rusqlite::Connection::open(dir.path().join("org-api-test.db")).unwrap();
            conn.execute(
                "INSERT INTO org_members (id, email, role, joined_at) \
                 VALUES ('mem1','gone@x.co','member',1)",
                [],
            )
            .unwrap();
            let now = chrono::Utc::now().timestamp();
            conn.execute(
                "INSERT INTO org_invites (token, created_at, expires_at) VALUES ('tok1',?1,?2)",
                rusqlite::params![now, now + 100],
            )
            .unwrap();
        }
        let (st, r) = send(&app, "DELETE", "/api/org/members/mem1", None, &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(r["ok"], json!(true));
        let (st, r) = send(&app, "DELETE", "/api/org/invites/tok1", None, &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(r["ok"], json!(true));
        // Python answers ok for a missing row too.
        let (st, r) = send(&app, "DELETE", "/api/org/members/never-existed", None, &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(r["ok"], json!(true));
        let conn = rusqlite::Connection::open(dir.path().join("org-api-test.db")).unwrap();
        let m: i64 = conn
            .query_row("SELECT COUNT(*) FROM org_members", [], |r| r.get(0))
            .unwrap();
        let i: i64 = conn
            .query_row("SELECT COUNT(*) FROM org_invites", [], |r| r.get(0))
            .unwrap();
        assert_eq!((m, i), (0, 0));
    }

    #[tokio::test]
    async fn a_tailnet_login_matching_an_accepted_member_signs_in_without_a_cookie() {
        let (app, _dir) = full_app();
        let (created, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/invites",
            r#"{"email":"alice@example.com","scope_level":"global","grant_host_access":true}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let token = serde_json::from_str::<Value>(&body).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        let peer: std::net::IpAddr = "100.64.7.8".parse().unwrap();
        // Before acceptance the login matches nobody.
        let (status, _, _) = TEST_TAILNET_LOGIN
            .scope((peer, "alice@example.com".into()), raw_send(&app, "GET", "/api/identity", "", &[]))
            .await;
        let before: Value = serde_json::from_str(
            &TEST_TAILNET_LOGIN
                .scope((peer, "alice@example.com".into()), raw_send(&app, "GET", "/api/identity", "", &[]))
                .await
                .2,
        )
        .unwrap_or(Value::Null);
        assert_ne!(before["is_local_member"], true, "{status} {before}");
        let (accepted, _, _) = raw_send(
            &app,
            "POST",
            &format!("/invite/{token}"),
            "email=alice%40example.com&name=Alice",
            &[("content-type", "application/x-www-form-urlencoded")],
        )
        .await;
        assert_eq!(accepted, StatusCode::SEE_OTHER);

        // No cookie: the tailnet login alone is the credential.
        let (status, headers, body) = TEST_TAILNET_LOGIN
            .scope((peer, "alice@example.com".into()), raw_send(&app, "GET", "/api/identity", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let identity: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(identity["email"], "alice@example.com");
        assert_eq!(identity["is_local_member"], true);
        assert!(headers.get(header::SET_COOKIE).is_none(), "no long-lived cookie is minted");

        // Another person's login is not Alice.
        let (_, _, body) = TEST_TAILNET_LOGIN
            .scope((peer, "mallory@example.com".into()), raw_send(&app, "GET", "/api/identity", "", &[]))
            .await;
        let identity: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        assert_ne!(identity["email"], "alice@example.com", "{identity}");

        // The owner's bearer stays the owner even from Alice's device.
        let (_, _, body) = TEST_TAILNET_LOGIN
            .scope(
                (peer, "alice@example.com".into()),
                raw_send(&app, "GET", "/api/identity", "", &[("authorization", "Bearer owner-token")]),
            )
            .await;
        let identity: Value = serde_json::from_str(&body).unwrap();
        assert_ne!(identity["is_local_member"], true, "{identity}");

        // Deleting the member revokes the tailnet sign-in at once.
        let (_, _, members) = raw_send(&app, "GET", "/api/org/members", "", &[("authorization", "Bearer owner-token")]).await;
        let members: Value = serde_json::from_str(&members).unwrap();
        let list = members.get("members").unwrap_or(&members);
        let id = list
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["email"] == "alice@example.com")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (deleted, _, _) = raw_send(&app, "DELETE", &format!("/api/org/members/{id}"), "", &[("authorization", "Bearer owner-token")]).await;
        assert_eq!(deleted, StatusCode::OK);
        let (_, _, body) = TEST_TAILNET_LOGIN
            .scope((peer, "alice@example.com".into()), raw_send(&app, "GET", "/api/identity", "", &[]))
            .await;
        let identity: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        assert_ne!(identity["is_local_member"], true, "{identity}");
    }

    /// mixpeek-security, 2026-12-18. A member's page carries no copy of the
    /// owner's UI proof, so nothing a member kept passes `owner_ui_proof`
    /// after removal: the guard on unattributed email and on mention grants.
    /// And on the owner's own tailnet device a forged member cookie no longer
    /// blocks the owner sign-in, while a real member's cookie still does.
    #[tokio::test]
    async fn a_member_page_holds_no_owner_proof_and_a_forged_cookie_blocks_nothing() {
        use crate::api::static_files::TEST_TAILNET_OWNER;
        let (app, dir) = full_app();
        let (_, _, body) = raw_send(&app, "POST", "/api/org/invites",
            r#"{"email":"kept@example.com","scope_level":"global","grant_host_access":true}"#,
            &[("authorization", "Bearer owner-token"), ("content-type", "application/json")]).await;
        let token = serde_json::from_str::<Value>(&body).unwrap()["token"].as_str().unwrap().to_string();
        let (_, headers, _) = raw_send(&app, "POST", &format!("/invite/{token}"),
            "email=kept%40example.com&name=Kept", &[("content-type", "application/x-www-form-urlencoded")]).await;
        let cookie = headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();

        let (_, _, shell) = raw_send(&app, "GET", "/", "", &[("cookie", &cookie)]).await;
        let kept = shell.split("window._AMUX_UI_TOKEN=").nth(1).and_then(|v| v.split(';').next())
            .map(|v| v.trim_matches('"').to_string()).expect("the shell names a UI token");
        let owner_guard = crate::api::session_verbs::ui_token_of(Some("owner-token"));
        assert!(!shell.contains(&owner_guard), "the member's page carries the owner's UI proof");

        // A real member's cookie on the owner's tailnet device keeps the member session.
        let (status, headers, _) = TEST_TAILNET_OWNER
            .scope((), raw_send(&app, "GET", "/", "", &[("cookie", &cookie)])).await;
        assert_eq!(status, StatusCode::OK, "a verified member was signed in as the owner");
        assert!(headers.get(header::SET_COOKIE).is_none());

        let (_, _, members) = raw_send(&app, "GET", "/api/org/members", "", &[("authorization", "Bearer owner-token")]).await;
        let members: Value = serde_json::from_str(&members).unwrap();
        let id = members.get("members").unwrap_or(&members).as_array().unwrap().iter()
            .find(|m| m["email"] == "kept@example.com").unwrap()["id"].as_str().unwrap().to_string();
        let (deleted, _, _) = raw_send(&app, "DELETE", &format!("/api/org/members/{id}"), "", &[("authorization", "Bearer owner-token")]).await;
        assert_eq!(deleted, StatusCode::OK);
        let state = AppState {
            store: Arc::new(Store::open(&dir.path().join("org-full-test.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: Some("owner-token".into()),
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let mut with_kept = HeaderMap::new();
        with_kept.insert("x-amux-ui-token", kept.parse().unwrap());
        assert!(!crate::api::session_verbs::owner_ui_proof(&state, &with_kept),
            "what a removed member kept still proves the owner");
        let mut with_owner = HeaderMap::new();
        with_owner.insert("x-amux-ui-token", owner_guard.parse().unwrap());
        assert!(crate::api::session_verbs::owner_ui_proof(&state, &with_owner), "control: the owner's guard passes");

        // The removed member's cookie, and a forged one, no longer block the owner.
        for planted in [cookie.as_str(), "amux_member=forged-by-a-page"] {
            let (status, headers, _) = TEST_TAILNET_OWNER
                .scope((), raw_send(&app, "GET", "/", "", &[("cookie", planted)])).await;
            assert_eq!(status, StatusCode::SEE_OTHER, "{planted}: the owner was not signed in");
            assert!(headers[header::SET_COOKIE].to_str().unwrap().starts_with(crate::api::static_files::OWNER_COOKIE), "{planted}");
        }
        // Control: without the tailnet owner, a forged cookie gets no owner session.
        let (_, headers, shell) = raw_send(&app, "GET", "/", "", &[("cookie", "amux_member=forged-by-a-page")]).await;
        assert!(headers.get(header::SET_COOKIE).is_none() && !shell.contains(&owner_guard));
    }

    /// Cookies ignore ports, so a page of a Craft or Apps-tab app can plant one of the
    /// sign-in's name. It locks nobody out and signs nobody in as someone else
    /// (mixpeek-security, 2026-12-26).
    #[tokio::test]
    async fn a_planted_sign_in_cookie_beside_the_real_one_changes_nothing() {
        let (app, _dir) = full_app();
        let mut cookies = Vec::new();
        for who in ["ann", "bob"] {
            let (_, _, body) = raw_send(&app, "POST", "/api/org/invites",
                &format!(r#"{{"email":"{who}@example.com","scope_level":"global","grant_host_access":true}}"#),
                &[("authorization", "Bearer owner-token"), ("content-type", "application/json")]).await;
            let token = serde_json::from_str::<Value>(&body).unwrap()["token"].as_str().unwrap().to_string();
            let (_, headers, _) = raw_send(&app, "POST", &format!("/invite/{token}"),
                &format!("email={who}%40example.com&name={who}"), &[("content-type", "application/x-www-form-urlencoded")]).await;
            cookies.push(headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string());
        }
        let (ann, bob) = (&cookies[0], &cookies[1]);
        let me = |cookie: String| { let app = app.clone(); async move { raw_send(&app, "GET", "/api/identity", "", &[("cookie", &cookie)]).await } };
        let (status, _, alone) = me(ann.clone()).await;
        assert!(status == StatusCode::OK && alone.contains("ann@example.com"), "premise: {status} {alone}");
        for with in [format!("amux_member=junk; {ann}"), format!("{ann}; amux_member=junk"), format!("amux_member=x; amux_member=y; {ann}; {ann}")] {
            let (status, _, body) = me(with.clone()).await;
            assert!(status == StatusCode::OK && body.contains("ann@example.com"), "{with}: {status} {body}");
        }
        // Two real people: whose request it is cannot be told, so it is nobody's.
        let (status, _, body) = me(format!("{ann}; {bob}")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("sign_in_cookie_twice"), "{body}");
        // Junk alone signs nobody in, sent once or twice.
        let (status, _, body) = me("amux_member=junk; amux_member=other".into()).await;
        assert!(status != StatusCode::OK || !body.contains("@example.com"), "{status} {body}");
    }

    #[test]
    fn a_member_of_one_group_gets_the_calendar_and_signatures_only_when_the_owner_opens_them() {
        let (get, post) = (Method::GET, Method::POST);
        for (may, method, path, want) in [
            ("", &get, "/api/cal-events", None), ("", &get, "/api/signatures", None), ("everything", &get, "/api/signatures", None),
            ("calendar", &get, "/api/cal-events", Some("calendar")), ("calendar", &post, "/api/cal-events", None), ("calendar", &get, "/api/cal-events/EVT-1", None),
            ("calendar", &get, "/api/signatures", None), ("signatures", &get, "/api/cal-events", None), ("signatures", &post, "/api/signatures/x/send", Some("signatures")),
            ("signatures", &get, "/api/signatures-old", None), (" Calendar , SIGNATURES", &get, "/api/signatures", Some("signatures")), ("calendar,signatures", &get, "/api/settings", None),
        ] {
            assert_eq!(opened_to_members(may, method, path), want, "{may:?} {method} {path}");
        }
    }

    #[tokio::test]
    async fn invite_acceptance_authenticates_attributes_and_revokes_a_local_member() {
        let (app, dir) = full_app();
        let (created, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/invites",
            r#"{"email":"guest@example.com","scope_level":"global","grant_host_access":true}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
                ("host", "tailnet-host:8824"),
                ("x-forwarded-proto", "https"),
            ],
        )
        .await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let invitation: Value = serde_json::from_str(&body).unwrap();
        let token = invitation["token"].as_str().unwrap();
        assert_eq!(
            invitation["url"],
            json!(format!("https://tailnet-host:8824/invite/{token}"))
        );

        let (landing, _, html) = raw_send(&app, "GET", &format!("/invite/{token}"), "", &[]).await;
        assert_eq!(landing, StatusCode::OK, "{html}");
        assert!(
            html.contains("guest@example.com") && html.contains("Join My Workspace"),
            "{html}"
        );

        let (accepted, headers, _) = raw_send(
            &app,
            "POST",
            &format!("/invite/{token}"),
            "email=guest%40example.com&name=Guest+User",
            &[("content-type", "application/x-www-form-urlencoded")],
        )
        .await;
        assert_eq!(accepted, StatusCode::SEE_OTHER);
        assert_eq!(headers[header::LOCATION], "/");
        let set_cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert!(
            set_cookie.contains("HttpOnly")
                && set_cookie.contains("Secure")
                && set_cookie.contains("SameSite=Lax"),
            "{set_cookie}"
        );
        let cookie = set_cookie.split(';').next().unwrap();

        let (identity_status, _, identity_body) =
            raw_send(&app, "GET", "/api/identity", "", &[("cookie", cookie)]).await;
        assert_eq!(identity_status, StatusCode::OK, "{identity_body}");
        let identity: Value = serde_json::from_str(&identity_body).unwrap();
        assert_eq!(identity["email"], "guest@example.com");
        assert_eq!(identity["is_local_member"], true);
        assert_eq!(identity["is_cloud"], false);
        assert_eq!(
            identity["access_scope"],
            json!({"level": "global", "name": ""})
        );

        // Authorship is derived from the verified invite cookie, not from a
        // caller-controlled creator field or ordinary worker/session header.
        // The same author must survive into both the card and its edit history.
        let (card_status, _, card_body) = raw_send(
            &app,
            "POST",
            "/api/board",
            r#"{"title":"member-authored","type":"chore","status":"backlog","creator":"spoofed-owner"}"#,
            &[
                ("cookie", cookie),
                ("content-type", "application/json"),
                ("x-amux-worker", "spoofed-worker"),
                ("x-amux-user-email", "spoofed@example.com"),
            ],
        )
        .await;
        assert_eq!(card_status, StatusCode::CREATED, "{card_body}");
        let card: Value = serde_json::from_str(&card_body).unwrap();
        assert_eq!(card["creator"], "member:guest@example.com");
        let card_id = card["id"].as_str().unwrap();
        let (patch_status, _, patch_body) = raw_send(
            &app,
            "PATCH",
            &format!("/api/board/{card_id}"),
            r#"{"desc_append":"member note"}"#,
            &[
                ("cookie", cookie),
                ("content-type", "application/json"),
                ("x-amux-session", "another-spoofed-worker"),
            ],
        )
        .await;
        assert_eq!(patch_status, StatusCode::OK, "{patch_body}");
        let patched: Value = serde_json::from_str(&patch_body).unwrap();
        assert!(
            patched["log"]
                .as_str()
                .is_some_and(|log| log.contains("member:guest@example.com: desc +11 chars")),
            "{patch_body}"
        );

        // The member shell cannot inherit the owner's bearer: real browser API
        // calls must continue to exercise the cookie boundary.
        let (shell_status, _, shell) = raw_send(&app, "GET", "/", "", &[("cookie", cookie)]).await;
        assert_eq!(shell_status, StatusCode::OK);
        assert!(shell.contains("window._AMUX_AUTH_TOKEN=\"\""), "{shell}");
        assert!(
            !shell.contains("window._AMUX_AUTH_TOKEN=\"owner-token\""),
            "{shell}"
        );

        let (members_status, _, members_body) =
            raw_send(&app, "GET", "/api/org/members", "", &[("cookie", cookie)]).await;
        assert_eq!(members_status, StatusCode::FORBIDDEN, "{members_body}");
        assert!(
            members_body.contains("organization administration"),
            "{members_body}"
        );

        let db = dir.path().join("org-full-test.db");
        let mut actor = String::new();
        // The request log is written by a background batch task; on a loaded CI
        // shard 500ms was not enough (#254 shard 8, twice). Poll up to 5s.
        for _ in 0..500 {
            actor = rusqlite::Connection::open(&db).unwrap().query_row(
                "SELECT amux_session FROM _amux_request_log WHERE path='/api/org/members' ORDER BY ts DESC LIMIT 1",
                [], |row| row.get(0)).optional().unwrap().unwrap_or_default();
            if !actor.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(actor, "member:guest@example.com");
        let mut board_actor = String::new();
        for _ in 0..500 {
            board_actor = rusqlite::Connection::open(&db)
                .unwrap()
                .query_row(
                    "SELECT amux_session FROM _amux_request_log \
                     WHERE path='/api/board' AND method='POST' ORDER BY ts DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .unwrap()
                .unwrap_or_default();
            if !board_actor.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(board_actor, "member:guest@example.com");

        // Each request keeps the sign-in alive; one left unused past the limit is nobody's.
        let conn = rusqlite::Connection::open(&db).unwrap();
        let seen: Option<i64> = conn.query_row("SELECT seen_at FROM org_invites WHERE token=?1", [token], |r| r.get(0)).unwrap();
        let now = chrono::Utc::now().timestamp();
        assert!(seen.is_some_and(|s| now - s < 60), "a request did not save that the sign-in was used: {seen:?}");
        let state = AppState {
            store: Arc::new(Store::open(&db).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let email = |m: Option<MemberIdentity>| m.map(|m| m.email);
        let used = email(lookup_member_within(&state, token, 3600).await.unwrap().unwrap());
        assert_eq!(used.as_deref(), Some("guest@example.com"));
        conn.execute("UPDATE org_invites SET seen_at=?1 WHERE token=?2", rusqlite::params![now - 7200, token]).unwrap();
        let unused = email(lookup_member_within(&state, token, 3600).await.unwrap().unwrap());
        assert_eq!(unused, None, "a sign-in unused for longer than the limit still let its member in");
        let no_limit = email(lookup_member_within(&state, token, 0).await.unwrap().unwrap());
        assert_eq!(no_limit.as_deref(), Some("guest@example.com"), "with no limit it does not end by itself");
        drop(conn);

        let member_id: String = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT id FROM org_members WHERE email='guest@example.com'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let (deleted, _, body) = raw_send(
            &app,
            "DELETE",
            &format!("/api/org/members/{member_id}"),
            "",
            &[("authorization", "Bearer owner-token")],
        )
        .await;
        assert_eq!(deleted, StatusCode::OK, "{body}");
        let (revoked, _, _) =
            raw_send(&app, "GET", "/api/org/members", "", &[("cookie", cookie)]).await;
        assert_eq!(revoked, StatusCode::UNAUTHORIZED);
        // Revocation must survive a page reload. The stale HttpOnly cookie is
        // still stored by the browser after its member row is deleted; the
        // public shell must not treat the now-unverified request as an owner
        // and bootstrap the owner's bearer into JavaScript.
        let (shell_status, _, revoked_shell) =
            raw_send(&app, "GET", "/", "", &[("cookie", cookie)]).await;
        assert_eq!(shell_status, StatusCode::OK);
        assert!(
            revoked_shell.contains("window._AMUX_AUTH_TOKEN=\"\""),
            "{revoked_shell}"
        );
        assert!(
            !revoked_shell.contains("window._AMUX_AUTH_TOKEN=\"owner-token\""),
            "{revoked_shell}"
        );
        let (replay, _, _) = raw_send(&app, "GET", &format!("/invite/{token}"), "", &[]).await;
        assert_eq!(replay, StatusCode::GONE);
    }

    /// The SANDBOX shape: no owner token (AMUX_AUTH_TOKEN=none behind a front
    /// door) must still bound a scoped member. require_bearer used to return
    /// before the member guard when no token was configured, so a scoped
    /// account reached any worker by name (sandbox.amux.io, 2026-10-07).
    #[tokio::test]
    async fn member_scope_is_enforced_when_no_owner_token_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("org-notoken.db");
        let store = Store::open(&db).unwrap();
        let state = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let app = crate::api::router(state);
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            for (id, name) in [("wrk_allowed", "allowed-worker"), ("wrk_other", "other-worker")] {
                conn.execute(
                    "INSERT INTO _amux_workers \
                     (id,display_name,name_aliases,cwd,provider,backend,environment,permissions,state,version,created_at,updated_at) \
                     VALUES (?1,?2,'[]','/tmp','claude','tmux','{}','[]','{\"state\":\"stopped\"}',0,'now','now')",
                    rusqlite::params![id, name],
                )
                .unwrap();
            }
        }
        let (created, _, body) = raw_send(&app, "POST", "/api/org/invites",
            r#"{"email":"nt-guest@example.com","scope_level":"worker","scope_name":"allowed-worker"}"#,
            &[("content-type", "application/json")]).await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let token = serde_json::from_str::<Value>(&body).unwrap()["token"].as_str().unwrap().to_string();
        let (accepted, headers, _) = raw_send(&app, "POST", &format!("/invite/{token}"),
            "email=nt-guest%40example.com&name=Guest", &[("content-type", "application/x-www-form-urlencoded")]).await;
        assert_eq!(accepted, StatusCode::SEE_OTHER);
        let cookie = headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
        let (allowed, _, _) = raw_send(&app, "GET", "/api/workers/wrk_allowed", "", &[("cookie", &cookie)]).await;
        assert_ne!(allowed, StatusCode::FORBIDDEN);
        let (denied, _, denied_body) = raw_send(&app, "GET", "/api/workers/wrk_other", "", &[("cookie", &cookie)]).await;
        assert_eq!(denied, StatusCode::FORBIDDEN, "no owner token must not mean no member scope: {denied_body}");
        let (admin, _, _) = raw_send(&app, "GET", "/api/org/members", "", &[("cookie", &cookie)]).await;
        assert_eq!(admin, StatusCode::FORBIDDEN);
        // Which screen opens first, and nothing about workers outside their grant.
        let (home, _, body) = raw_send(&app, "GET", "/api/intent/home", "", &[("cookie", &cookie)]).await;
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((home, &v["home"], &v["workers_counted"], &v["helpers_from_chat"]), (StatusCode::OK, &json!("intent"), &json!(0), &json!(0)), "{body}");
        assert_eq!(raw_send(&app, "GET", "/api/intent/outcomes", "", &[("cookie", &cookie)]).await.0, StatusCode::FORBIDDEN);

        // Removed while a live stream is open (2026-12-19): the cookie stopped naming a member, the
        // request fell through to local trust, and the person just removed was the host owner until
        // the door's one-minute cache ran out. The open stream was never rechecked at all.
        let live = app.clone().oneshot(Request::builder().uri("/api/events").header("cookie", &cookie).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(live.status(), StatusCode::OK);
        let id: String = rusqlite::Connection::open(&db).unwrap()
            .query_row("SELECT id FROM org_members WHERE email='nt-guest@example.com'", [], |r| r.get(0)).unwrap();
        let (deleted, _, body) = raw_send(&app, "DELETE", &format!("/api/org/members/{id}"), "", &[]).await;
        assert_eq!(deleted, StatusCode::OK, "{body}");
        for (method, path) in [("GET", "/api/org/members"), ("GET", "/api/workers/wrk_other"), ("GET", "/api/board"), ("POST", "/api/org/invites"), ("GET", "/api/events"), ("POST", "/mcp"), ("GET", "/tools/x"), ("POST", "/api/identity")] {
            let (code, headers, body) = raw_send(&app, method, path, "{}", &[("cookie", &cookie), ("content-type", "application/json")]).await;
            assert_eq!(code, StatusCode::UNAUTHORIZED, "{method} {path}: {body}");
            assert!(headers[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=0"));
        }
        // The door reads this to learn the member is gone: it must answer, and say so.
        let (code, _, who) = raw_send(&app, "GET", "/api/identity", "", &[("cookie", &cookie)]).await;
        assert_eq!((code, serde_json::from_str::<Value>(&who).unwrap()["is_local_member"].as_bool()), (StatusCode::OK, Some(false)), "{who}");
        tokio::time::timeout(std::time::Duration::from_secs(30), axum::body::to_bytes(live.into_body(), usize::MAX)).await
            .expect("the open stream ends once its member is removed").unwrap();
        // The owner (the door forwards no member cookie for them) is unaffected.
        assert_eq!(raw_send(&app, "GET", "/api/org/members", "", &[]).await.0, StatusCode::OK);
    }

    /// An admin member manages the vault as themselves (owner, 2026-10-26: "make
    /// sure owner and doron are admins i need to be able to create VAULT keys").
    /// Only the owner sets the role; a forged marker, a plain member and a
    /// group-scoped "admin" stay refused.
    #[tokio::test]
    async fn an_admin_member_manages_the_vault_and_nobody_else_becomes_one() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("org-admin.db");
        let state = AppState {
            store: Arc::new(Store::open(&db).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let app = crate::api::router(state);
        rusqlite::Connection::open(&db).unwrap().execute(
            "INSERT INTO _amux_workers \
             (id,display_name,name_aliases,cwd,provider,backend,environment,permissions,state,version,created_at,updated_at) \
             VALUES ('wrk_one','one-worker','[]','/tmp','claude','tmux','{}','[]','{\"state\":\"stopped\"}',0,'now','now')",
            [],
        ).unwrap();
        let join = |email: &'static str, scope: &'static str| {
            let app = app.clone();
            async move {
                let body = if scope == "global" {
                    format!(r#"{{"email":"{email}","scope_level":"global","grant_host_access":true}}"#)
                } else {
                    format!(r#"{{"email":"{email}","scope_level":"worker","scope_name":"{scope}"}}"#)
                };
                let (st, _, b) = raw_send(&app, "POST", "/api/org/invites", &body, &[("content-type", "application/json")]).await;
                assert_eq!(st, StatusCode::CREATED, "{b}");
                let token = serde_json::from_str::<Value>(&b).unwrap()["token"].as_str().unwrap().to_string();
                let form = format!("email={}&name=x", email.replace('@', "%40"));
                let (st, h, _) = raw_send(&app, "POST", &format!("/invite/{token}"), &form,
                    &[("content-type", "application/x-www-form-urlencoded")]).await;
                assert_eq!(st, StatusCode::SEE_OTHER);
                h[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string()
            }
        };
        let owner = join("admin-e@example.com", "global").await;
        let grouped = join("admin-g@example.com", "one-worker").await;
        let vault = |cookie: String, extra: Option<(&'static str, &'static str)>| {
            let app = app.clone();
            async move {
                let mut h = vec![("content-type", "application/json"), ("cookie", cookie.as_str())];
                if let Some(x) = extra { h.push(x); }
                raw_send(&app, "POST", "/api/vault/secrets", r#"{"key":"ADMIN_TEST_KEY","value":"v"}"#, &h).await
            }
        };
        let refused = |st: StatusCode, b: &str| st == StatusCode::FORBIDDEN && b.contains("only the owner");
        let (st, _, b) = vault(owner.clone(), None).await;
        assert!(refused(st, &b), "a plain member managed the vault: {st} {b}");
        let (st, _, b) = vault(owner.clone(), Some(("x-amux-local-member-admin", "1"))).await;
        assert!(refused(st, &b), "a forged admin marker was trusted: {st} {b}");

        // A member cannot make themselves an admin; the owner can.
        let id_of = |email: &'static str| {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.query_row("SELECT id FROM org_members WHERE email=?1", [email], |r| r.get::<_, String>(0)).unwrap()
        };
        let (eid, gid) = (id_of("admin-e@example.com"), id_of("admin-g@example.com"));
        let (st, _, _) = raw_send(&app, "PATCH", &format!("/api/org/members/{eid}"), r#"{"role":"admin"}"#,
            &[("content-type", "application/json"), ("cookie", owner.as_str())]).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a member set their own role");
        let (st, _, b) = raw_send(&app, "PATCH", &format!("/api/org/members/{eid}"), r#"{"role":"root"}"#,
            &[("content-type", "application/json")]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        for id in [&eid, &gid] {
            let (st, _, b) = raw_send(&app, "PATCH", &format!("/api/org/members/{id}"), r#"{"role":"admin"}"#,
                &[("content-type", "application/json")]).await;
            assert_eq!(st, StatusCode::OK, "{b}");
        }
        let (st, _, b) = vault(owner.clone(), None).await;
        assert!(!refused(st, &b), "an admin member was refused the vault: {st} {b}");
        let (st, _, b) = vault(grouped, None).await;
        // Refused before the vault even looks (the scope guard), which is the point.
        assert_eq!(st, StatusCode::FORBIDDEN, "a scoped admin reached the whole server's vault: {b}");

        // Taken back by the owner, refused again.
        raw_send(&app, "PATCH", &format!("/api/org/members/{eid}"), r#"{"role":"member"}"#,
            &[("content-type", "application/json")]).await;
        let (st, _, b) = vault(owner, None).await;
        assert!(refused(st, &b), "a former admin kept the vault: {st} {b}");
    }

    #[tokio::test]
    async fn worker_scope_is_enforced_and_owner_rescope_reaches_the_existing_cookie() {
        let (app, dir) = full_app();
        let db = dir.path().join("org-full-test.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            for (id, name) in [
                ("wrk_allowed", "allowed-worker"),
                ("wrk_other", "other-worker"),
            ] {
                conn.execute(
                    "INSERT INTO _amux_workers \
                     (id,display_name,name_aliases,cwd,provider,backend,environment,permissions,state,version,created_at,updated_at) \
                     VALUES (?1,?2,'[]','/tmp','claude','tmux','{}','[]','{\"state\":\"stopped\"}',0,'now','now')",
                    rusqlite::params![id, name],
                )
                .unwrap();
            }
        }

        let (created, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/teams",
            // Team creation accepts a registry id but stores the canonical
            // display/session name used by fleet and board authorization.
            r#"{"name":"Équipe autorisée","scope_level":"worker","scope_name":"wrk_allowed"}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let team: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(team["scope_level"], "worker");
        assert_eq!(team["scope_name"], "allowed-worker");
        let team_id = team["id"].as_str().unwrap();
        let invite_payload =
            json!({"email":"worker-guest@example.com","team_id":team_id}).to_string();
        let (created, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/invites",
            &invite_payload,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let invitation: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(invitation["team_id"], team_id);
        let token = invitation["token"].as_str().unwrap();
        let (accepted, headers, _) = raw_send(
            &app,
            "POST",
            &format!("/invite/{token}"),
            "email=worker-guest%40example.com&name=Scoped+Guest",
            &[("content-type", "application/x-www-form-urlencoded")],
        )
        .await;
        assert_eq!(accepted, StatusCode::SEE_OTHER);
        let cookie = headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();

        let (identity_status, _, identity_body) =
            raw_send(&app, "GET", "/api/identity", "", &[("cookie", cookie)]).await;
        assert_eq!(identity_status, StatusCode::OK, "{identity_body}");
        let identity: Value = serde_json::from_str(&identity_body).unwrap();
        assert_eq!(
            identity["access_scope"],
            json!({"level": "worker", "name": "allowed-worker"})
        );
        assert_eq!(
            identity["team"],
            json!({"id":team_id,"name":"Équipe autorisée"})
        );

        let (allowed, _, _) = raw_send(
            &app,
            "GET",
            "/api/workers/wrk_allowed",
            "",
            &[("cookie", cookie)],
        )
        .await;
        assert_ne!(allowed, StatusCode::FORBIDDEN);
        let (denied, _, denied_body) = raw_send(
            &app,
            "GET",
            "/api/workers/wrk_other",
            "",
            &[("cookie", cookie)],
        )
        .await;
        assert_eq!(denied, StatusCode::FORBIDDEN, "{denied_body}");
        let (admin, _, _) =
            raw_send(&app, "GET", "/api/org/members", "", &[("cookie", cookie)]).await;
        assert_eq!(admin, StatusCode::FORBIDDEN);
        let (sync, _, _) = raw_send(&app, "GET", "/api/sync", "", &[("cookie", cookie)]).await;
        assert_eq!(sync, StatusCode::FORBIDDEN);

        // Receipts describe workspace-wide commands. A scoped membership must
        // not read another worker's metadata through a caller-supplied filter.
        for path in [
            "/api/interactions/recent",
            "/api/interactions/int_other",
            "/api/interactions/int_other/effects",
            "/api/interactions/int_other/why",
            "/api/debug/interactions",
            "/api/state/summary?scope=worker:other",
        ] {
            let (status, _, body) = raw_send(&app, "GET", path, "", &[("cookie", cookie)]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        }

        let member_id: String = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT id FROM org_members WHERE email='worker-guest@example.com'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let (rescoped, _, rescope_body) = raw_send(
            &app,
            "PATCH",
            &format!("/api/org/members/{member_id}"),
            r#"{"team_id":"team_global","grant_host_access":true}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(rescoped, StatusCode::OK, "{rescope_body}");
        let (now_allowed, _, _) = raw_send(
            &app,
            "GET",
            "/api/workers/wrk_other",
            "",
            &[("cookie", cookie)],
        )
        .await;
        assert_ne!(
            now_allowed,
            StatusCode::FORBIDDEN,
            "same cookie must observe the rescope"
        );
        let (_, _, identity_body) =
            raw_send(&app, "GET", "/api/identity", "", &[("cookie", cookie)]).await;
        let identity: Value = serde_json::from_str(&identity_body).unwrap();
        assert_eq!(
            identity["access_scope"],
            json!({"level": "global", "name": ""})
        );

        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE org_members SET team_id='missing-team',scope_level='global',scope_name='' WHERE id=?1",
                [&member_id],
            )
            .unwrap();
        let (_, _, identity_body) =
            raw_send(&app, "GET", "/api/identity", "", &[("cookie", cookie)]).await;
        let identity: Value = serde_json::from_str(&identity_body).unwrap();
        assert_eq!(
            identity["access_scope"],
            json!({"level": "worker", "name": "__invalid_team_scope__"})
        );
        let (fails_closed, _, _) = raw_send(
            &app,
            "GET",
            "/api/workers/wrk_other",
            "",
            &[("cookie", cookie)],
        )
        .await;
        assert_eq!(fails_closed, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn group_team_join_reaches_only_workers_with_the_exact_group_tag() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(
            home.path().join("sessions/allowed-worker.env"),
            "CC_TAGS=research,priority-p1\n",
        )
        .unwrap();
        std::fs::write(
            home.path().join("sessions/other-worker.env"),
            "CC_TAGS=research-archive\n",
        )
        .unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (app, _dir) = full_app();

        let (created, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/teams",
            r#"{"name":"Research","scope_level":"group","scope_name":"research"}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let team: Value = serde_json::from_str(&body).unwrap();
        let team_id = team["id"].as_str().unwrap();
        let payload = json!({"email":"group@example.com","team_id":team_id}).to_string();
        let (created, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/invites",
            &payload,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let invite: Value = serde_json::from_str(&body).unwrap();
        let token = invite["token"].as_str().unwrap();
        let (accepted, headers, _) = raw_send(
            &app,
            "POST",
            &format!("/invite/{token}"),
            "email=group%40example.com&name=Group+Member",
            &[("content-type", "application/x-www-form-urlencoded")],
        )
        .await;
        assert_eq!(accepted, StatusCode::SEE_OTHER);
        let cookie = headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let (_, _, identity_body) =
            raw_send(&app, "GET", "/api/identity", "", &[("cookie", cookie)]).await;
        let identity: Value = serde_json::from_str(&identity_body).unwrap();
        assert_eq!(identity["team"], json!({"id":team_id,"name":"Research"}));
        assert_eq!(
            identity["access_scope"],
            json!({"level":"group","name":"research"})
        );

        let (allowed, _, _) = raw_send(
            &app,
            "GET",
            "/api/sessions/allowed-worker/output",
            "",
            &[("cookie", cookie)],
        )
        .await;
        assert_ne!(allowed, StatusCode::FORBIDDEN);
        let (denied, _, body) = raw_send(
            &app,
            "GET",
            "/api/sessions/other-worker/output",
            "",
            &[("cookie", cookie)],
        )
        .await;
        assert_eq!(denied, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn team_lifecycle_refuses_to_delete_a_team_that_still_grants_access() {
        let (app, _dir) = full_app();
        let (created, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/teams",
            r#"{"name":"Temporary","scope_level":"global","scope_name":"","grant_host_access":true}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(created, StatusCode::CREATED, "{body}");
        let team: Value = serde_json::from_str(&body).unwrap();
        let team_id = team["id"].as_str().unwrap();

        let payload = json!({"team_id":team_id,"grant_host_access":true}).to_string();
        let (invited, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/invites",
            &payload,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(invited, StatusCode::CREATED, "{body}");
        let invite: Value = serde_json::from_str(&body).unwrap();
        let token = invite["token"].as_str().unwrap();
        let (blocked, _, body) = raw_send(
            &app,
            "DELETE",
            &format!("/api/org/teams/{team_id}"),
            "",
            &[("authorization", "Bearer owner-token")],
        )
        .await;
        assert_eq!(blocked, StatusCode::CONFLICT, "{body}");

        let (revoked, _, body) = raw_send(
            &app,
            "DELETE",
            &format!("/api/org/invites/{token}"),
            "",
            &[("authorization", "Bearer owner-token")],
        )
        .await;
        assert_eq!(revoked, StatusCode::OK, "{body}");
        let (patched, _, body) = raw_send(
            &app,
            "PATCH",
            &format!("/api/org/teams/{team_id}"),
            r#"{"name":"Temporary renamed","scope_level":"global","scope_name":""}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(patched, StatusCode::OK, "{body}");
        let (deleted, _, body) = raw_send(
            &app,
            "DELETE",
            &format!("/api/org/teams/{team_id}"),
            "",
            &[("authorization", "Bearer owner-token")],
        )
        .await;
        assert_eq!(deleted, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn an_invite_refuses_a_scope_target_that_does_not_exist() {
        let (app, _dir) = full_app();
        let (status, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/invites",
            r#"{"scope_level":"group","scope_name":"not-a-real-group"}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("scope target does not exist"), "{body}");
    }

    #[tokio::test]
    async fn email_bound_invite_refuses_a_different_email_without_consuming_it() {
        let (app, _dir) = full_app();
        let (_, _, body) = raw_send(
            &app,
            "POST",
            "/api/org/invites",
            r#"{"email":"right@example.com","scope_level":"global","grant_host_access":true}"#,
            &[
                ("authorization", "Bearer owner-token"),
                ("content-type", "application/json"),
            ],
        )
        .await;
        let invitation: Value = serde_json::from_str(&body).unwrap();
        let token = invitation["token"].as_str().unwrap();
        let (wrong, _, _) = raw_send(
            &app,
            "POST",
            &format!("/invite/{token}"),
            "email=wrong%40example.com&name=Wrong",
            &[("content-type", "application/x-www-form-urlencoded")],
        )
        .await;
        assert_eq!(wrong, StatusCode::FORBIDDEN);
        let (still_live, _, _) = raw_send(&app, "GET", &format!("/invite/{token}"), "", &[]).await;
        assert_eq!(still_live, StatusCode::OK);
    }

    /// An UNBOUND (open) invite must not let a caller claim an existing member's
    /// identity by submitting that member's email (uc.surf report, 2026-12-24).
    /// Before the fix, an open global invite + an admin's email returned an
    /// `amux_member` cookie bound to the admin row with `role` preserved.
    #[tokio::test]
    async fn unbound_invite_cannot_claim_an_existing_member_identity() {
        let (app, dir) = full_app();
        let db = dir.path().join("org-full-test.db");
        let owner = &[
            ("authorization", "Bearer owner-token"),
            ("content-type", "application/json"),
        ];
        // Seed an existing admin member via a bound invite, then promote them.
        let (_, _, b) = raw_send(
            &app, "POST", "/api/org/invites",
            r#"{"email":"admin@example.com","scope_level":"global","grant_host_access":true}"#,
            owner,
        ).await;
        let bound = serde_json::from_str::<Value>(&b).unwrap()["token"].as_str().unwrap().to_string();
        let (st, _, _) = raw_send(
            &app, "POST", &format!("/invite/{bound}"),
            "email=admin%40example.com&name=Admin",
            &[("content-type", "application/x-www-form-urlencoded")],
        ).await;
        assert_eq!(st, StatusCode::SEE_OTHER);
        let admin_id: String = rusqlite::Connection::open(&db).unwrap()
            .query_row("SELECT id FROM org_members WHERE email=?1", ["admin@example.com"], |r| r.get(0)).unwrap();
        let (st, _, _) = raw_send(
            &app, "PATCH", &format!("/api/org/members/{admin_id}"),
            r#"{"role":"admin"}"#, owner,
        ).await;
        assert_eq!(st, StatusCode::OK);

        // Create an UNBOUND (no email) global invite.
        let (_, _, b) = raw_send(
            &app, "POST", "/api/org/invites",
            r#"{"scope_level":"global","grant_host_access":true}"#, owner,
        ).await;
        let open = serde_json::from_str::<Value>(&b).unwrap()["token"].as_str().unwrap().to_string();

        // Attacker submits the admin's email to the open invite.
        let (st, headers, _) = raw_send(
            &app, "POST", &format!("/invite/{open}"),
            "email=admin%40example.com&name=attacker",
            &[("content-type", "application/x-www-form-urlencoded")],
        ).await;

        // No session may be handed back for the existing member.
        assert_ne!(st, StatusCode::SEE_OTHER, "open invite minted a session for an existing member");
        assert!(!headers.contains_key(header::SET_COOKIE), "open invite set an amux_member cookie for an existing member");

        // The open invite is not consumed, and the admin row is untouched.
        let (still_live, _, _) = raw_send(&app, "GET", &format!("/invite/{open}"), "", &[]).await;
        assert_eq!(still_live, StatusCode::OK, "the open invite was consumed by the refused attempt");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let role: String = conn.query_row("SELECT role FROM org_members WHERE email=?1", ["admin@example.com"], |r| r.get(0)).unwrap();
        assert_eq!(role, "admin", "the admin row changed");
        let members: i64 = conn.query_row("SELECT COUNT(*) FROM org_members", [], |r| r.get(0)).unwrap();
        assert_eq!(members, 1, "a stray member row was created");
    }
}

#[cfg(test)]
mod member_file_tests {
    use super::*;

    #[test]
    fn file_targets_come_from_the_right_place_and_dotdot_cannot_climb() {
        let u: Uri = "/api/file/raw?path=%2Fhome%2Famux%2Fcontoso%2Fa.md".parse().unwrap();
        assert_eq!(member_file_target("/api/file/raw", &u).unwrap(), std::path::PathBuf::from("/home/amux/contoso/a.md"));
        let u: Uri = "/api/file/raw-path/home/amux/contoso/a%20b+c.html".parse().unwrap();
        assert_eq!(member_file_target("/api/file/raw-path/home/amux/contoso/a%20b+c.html", &u).unwrap(),
            std::path::PathBuf::from("/home/amux/contoso/a b+c.html"));
        let u: Uri = "/api/fs/delete?path=/x".parse().unwrap();
        assert!(member_file_target("/api/fs/delete", &u).is_none(), "only read routes are file targets");
        assert!(canonical_or_lexical(std::path::Path::new("/nonexistent-amux/contoso/../../etc/passwd")).is_none());
        assert!(canonical_or_lexical(std::path::Path::new("relative/path")).is_none());
    }
}
