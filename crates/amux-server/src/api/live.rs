//! Live views: tell every open dashboard which of its views a write changed.
//!
//! Owner, 2026-12-08 (MSG-133820), on the Outbound tab: "Make it so all
//! screens real time update. For example this should update without me
//! refreshing." The tab refreshed on a 30 s timer and nothing else, because no
//! write behind it said anything: outbound_requests, crm_touches, social_queue
//! and bridge_outbound all committed with `events: vec![]`, and a held email is
//! a FILE, which the store never sees.
//!
//! ONE SIGNAL, TWO SOURCES. A view subscribes to a KEY (`outbound`, `social`,
//! `calls`, ...), and the SSE stream turns keys into the existing
//! `{"type":"invalidate","keys":[...]}` event the client already parses.
//! - Database writes need no call site at all. The writer connection carries an
//!   SQLite update hook (db::writer_loop) that names every table a transaction
//!   touched; [`keys_for_table`] maps a table to the views that read it, and the
//!   keys are published only after the transaction commits. So the ~80 write
//!   sites on these tables, in handlers and in background senders alike, are
//!   covered by one table, and a new write site is covered without anyone
//!   remembering to add an event.
//! - A screen whose record is a FILE (policies, connectors, apps, habits) is
//!   covered by the route that writes it: [`keys_for_route`] maps a path to its
//!   views, and [`layer`] publishes them when such a write succeeds.
//! - What neither sees (the held-email files in api/email_approval.rs, mail that
//!   arrives at Gmail) calls [`touch`] itself.
//!
//! A key carries no data, so a scoped member's stream gets it too: it says
//! "refetch", and the refetch is filtered at the read boundary like any other.
//!
//! Log signal: every published key is counted per key, and [`stats`] is joined
//! into `/api/debug/sse` as `live_invalidates`, beside the stream's own gauges.
//! The client counts the refreshes it ran (`verdict=live_view_refreshed`).

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

/// Every key this server publishes, for the docs and the lagged-client path:
/// a client that missed keys is told all of them.
pub const KEYS: &[&str] = &["outbound", "social", "calls", "schedules", "calendar", "journal", "crm", "email", "policies", "connectors",
    "skills", "habits", "pages", "models", "dictation", "photos", "boxes", "bookings", "network", "ledger"];

/// The views a write to `table` changes. Empty for every table no view reads.
///
/// The Outbound feed (api/outbound_feed.rs) is a projection over five tables
/// plus the email-approval files; each is listed here so a write from any
/// path, a worker's POST or a sender's state change, reaches the open tab.
pub fn keys_for_table(table: &str) -> &'static [&'static str] {
    match table {
        "outbound_requests" | "_amux_approval_cards" => &["outbound", "ledger"],
        "bridge_outbound" => &["outbound"],
        // Written only when something was refused (runtime_jobs/ledger_rollup.rs).
        "_amux_ledger_stops" => &["ledger"],
        "crm_touches" => &["outbound", "crm"],
        "social_queue" => &["outbound", "social"],
        "social_slots" | "social_posts" => &["social"],
        "calls" => &["calls"],
        "schedules" | "schedule_runs" | "schedule_audit" => &["schedules"],
        "cal_events" => &["calendar"],
        "journal_entries" => &["journal"],
        "skills" => &["skills"],
        t if t.starts_with("crm_") => &["crm"],
        t if t.starts_with("bk_") => &["bookings"],
        _ => &[],
    }
}

/// The views a successful write to `path` changes, for records kept in files.
/// A test or a dry run posts here too; a refetch that finds nothing new is a 304.
pub fn keys_for_route(path: &str) -> &'static [&'static str] {
    const ROUTES: &[(&str, &[&str])] = &[
        ("/api/gmail/", &["email"]),
        ("/api/email/send", &["email"]),
        ("/api/email/reply", &["email"]),
        ("/api/policy", &["policies"]),
        ("/api/connectors", &["connectors"]),
        ("/api/habits", &["habits"]),
        ("/api/skills", &["skills"]),
        ("/api/page-links", &["pages"]),
        ("/api/inference/", &["models"]),
        ("/api/dictation/dict", &["dictation"]),
        ("/api/dictation/config", &["dictation"]),
        ("/api/dictation/snippets", &["dictation"]),
        ("/api/photos", &["photos"]),
        ("/api/boxes", &["boxes"]),
        ("/api/network", &["network"]),
    ];
    // "/api/policy" is that route and what is under it, never "/api/policyholder".
    ROUTES
        .iter()
        .find(|(p, _)| path.strip_prefix(p).is_some_and(|rest| p.ends_with('/') || rest.is_empty() || rest.starts_with('/')))
        .map_or(&[], |(_, keys)| keys)
}

/// The largest answer that is given a tag. A longer one is sent as it is.
const TAG_MAX: u64 = 16 * 1024 * 1024;

/// Wraps every route: a write that succeeded names the views it changed, and a
/// JSON answer carries a tag of its content, so a page that asks again with
/// `If-None-Match` gets `304` and no body when nothing is different. The handler
/// still runs, with its own access checks; what is saved is the transfer and the
/// page's redraw. An answer that sets its own `ETag` keeps it.
pub async fn layer(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    use axum::http::{header, HeaderValue, Method, StatusCode};
    use axum::response::IntoResponse;
    use axum::body::HttpBody as _;
    let read = req.method() == Method::GET;
    let write_keys = if read || req.method() == Method::HEAD || req.method() == Method::OPTIONS { &[] } else { keys_for_route(req.uri().path()) };
    let api = req.uri().path().starts_with("/api/");
    let asked = req.headers().get(header::IF_NONE_MATCH).cloned();
    let res = next.run(req).await;
    if res.status().is_success() {
        write_keys.iter().copied().for_each(touch);
    }
    let h = res.headers();
    let json = h.get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    let sized = res.body().size_hint().exact().is_some_and(|n| n <= TAG_MAX);
    if !(read && api && json && sized && res.status() == StatusCode::OK)
        || h.contains_key(header::ETAG) || h.contains_key(header::SET_COOKIE) || h.contains_key(header::CONTENT_ENCODING)
    {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let bytes = match axum::body::to_bytes(body, TAG_MAX as usize).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(target: "amux::live", error = %e, measured = false, verdict = "answer_tag_failed", "an answer could not be read to tag it");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    use sha2::{Digest, Sha256};
    let hash: String = Sha256::digest(&bytes).iter().take(12).map(|b| format!("{b:02x}")).collect();
    let tag = format!("W/\"j-{hash}\"");
    if let Ok(v) = HeaderValue::from_str(&tag) {
        parts.headers.insert(header::ETAG, v);
    }
    // The page keeps its own copy and leaves secrets out of it (state/readcache.mjs).
    // The browser must not keep a second one just because there is a tag now.
    parts.headers.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    let same = asked.as_ref().and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|t| t.trim() == tag));
    if same {
        parts.status = StatusCode::NOT_MODIFIED;
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.remove(header::CONTENT_TYPE);
        return axum::response::Response::from_parts(parts, axum::body::Body::empty());
    }
    axum::response::Response::from_parts(parts, axum::body::Body::from(bytes))
}

/// The broadcast every SSE connection subscribes to. One key per message.
pub fn channel() -> &'static tokio::sync::broadcast::Sender<&'static str> {
    static TX: OnceLock<tokio::sync::broadcast::Sender<&'static str>> = OnceLock::new();
    TX.get_or_init(|| tokio::sync::broadcast::channel(1024).0)
}

fn counts() -> &'static Mutex<BTreeMap<&'static str, u64>> {
    static C: OnceLock<Mutex<BTreeMap<&'static str, u64>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Publish that `key`'s view changed. Cheap and never blocks: with no stream
/// attached the send fails and only the counter moves.
pub fn touch(key: &'static str) {
    if let Ok(mut c) = counts().lock() {
        *c.entry(key).or_insert(0) += 1;
    }
    // An Err only means no dashboard holds a stream right now: nothing to tell.
    if channel().send(key).is_err() {
        tracing::trace!(target: "amux::live", key, verdict = "live_invalidate_unheard", "no open dashboard to tell");
    }
}

/// Per-key publish counts since this process started (volatile, like the rest
/// of /api/debug/sse). `None` when the counter could not be read, so a zero is
/// never confused with an unread counter.
pub fn stats() -> Option<BTreeMap<&'static str, u64>> {
    counts().lock().ok().map(|c| c.clone())
}

/// The invalidate event for a set of keys, in the shape app.js parses.
pub fn invalidate_payload(keys: &[&str]) -> String {
    format!(
        "{{\"type\":\"invalidate\",\"keys\":{}}}",
        serde_json::to_string(keys).unwrap_or_else(|_| "[]".into())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_outbound_source_table_names_the_outbound_view() {
        for t in ["outbound_requests", "crm_touches", "social_queue", "bridge_outbound", "_amux_approval_cards"] {
            assert!(keys_for_table(t).contains(&"outbound"), "{t} feeds the Outbound tab");
        }
        assert!(keys_for_table("crm_contacts").contains(&"crm"));
        assert_eq!(keys_for_table("bk_bookings"), &["bookings"], "a visitor's booking reaches the open Scheduling tab");
        assert!(keys_for_table("_amux_state_events").is_empty(), "a table no view reads publishes nothing");
        for t in ["outbound_requests", "crm_touches", "social_queue", "calls", "schedules", "cal_events", "journal_entries", "crm_deals"] {
            for k in keys_for_table(t) {
                assert!(KEYS.contains(k), "{k} is listed in KEYS");
            }
        }
    }

    #[test]
    fn the_payload_is_the_invalidate_shape_the_client_parses() {
        assert_eq!(invalidate_payload(&["outbound", "social"]), r#"{"type":"invalidate","keys":["outbound","social"]}"#);
    }

    #[test]
    fn a_route_names_its_views_and_nothing_that_only_starts_the_same() {
        assert_eq!(keys_for_route("/api/policy"), ["policies"]);
        assert_eq!(keys_for_route("/api/connectors/slack/credentials"), ["connectors"]);
        assert_eq!(keys_for_route("/api/gmail/threads/modify"), ["email"]);
        assert!(keys_for_route("/api/policyholder").is_empty());
        assert!(keys_for_route("/api/board").is_empty(), "the board has its own events");
        for p in ["/api/gmail/x", "/api/policy", "/api/connectors", "/api/habits", "/api/skills", "/api/page-links", "/api/inference/x", "/api/dictation/dict", "/api/photos", "/api/boxes"] {
            let keys = keys_for_route(p);
            assert!(!keys.is_empty() && keys.iter().all(|k| KEYS.contains(k)), "{p}");
        }
    }

    use axum::{body::Body, http::{Request, StatusCode}, routing::get, Json, Router};
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route("/api/x", get(|| async { Json(serde_json::json!({"a": 1})) }).put(|| async { StatusCode::OK }))
            .route("/api/own", get(|| async { ([("etag", "\"mine\"")], Json(1)) }))
            .route("/api/bad", get(|| async { (StatusCode::BAD_REQUEST, Json(1)) }))
            .route("/page", get(|| async { Json(1) }))
            .route("/api/habits", get(|| async { Json(1) }).put(|| async { StatusCode::OK }).post(|| async { StatusCode::BAD_REQUEST }))
            .layer(axum::middleware::from_fn(layer))
    }
    async fn ask(method: &str, path: &str, tag: Option<&str>) -> (StatusCode, Option<String>, usize) {
        let mut r = Request::builder().method(method).uri(path);
        if let Some(t) = tag { r = r.header("if-none-match", t); }
        let res = app().oneshot(r.body(Body::empty()).unwrap()).await.unwrap();
        let etag = res.headers().get("etag").map(|v| v.to_str().unwrap().to_string());
        let status = res.status();
        (status, etag, axum::body::to_bytes(res.into_body(), 1000).await.unwrap().len())
    }

    #[tokio::test]
    async fn the_same_answer_asked_for_again_sends_no_body() {
        let (st, tag, n) = ask("GET", "/api/x", None).await;
        assert_eq!((st, n), (StatusCode::OK, 7));
        let tag = tag.expect("a JSON answer carries a tag");
        assert_eq!(ask("GET", "/api/x", Some(&tag)).await, (StatusCode::NOT_MODIFIED, Some(tag.clone()), 0));
        assert_eq!(ask("GET", "/api/x", Some("W/\"j-old\"")).await.0, StatusCode::OK, "another tag gets the answer");
        assert_eq!(ask("GET", "/api/own", None).await.1.as_deref(), Some("\"mine\""), "a handler's own tag stands");
        assert_eq!(ask("GET", "/api/bad", None).await.1, None, "an error is never remembered");
        assert_eq!(ask("GET", "/page", None).await.1, None);
    }

    #[tokio::test]
    async fn only_a_write_that_succeeded_names_its_view() {
        let mut rx = channel().subscribe();
        let mut heard = || { let mut n = 0; while let Ok(k) = rx.try_recv() { n += usize::from(k == "habits"); } n };
        ask("GET", "/api/habits", None).await;
        ask("POST", "/api/habits", None).await;
        assert_eq!(heard(), 0, "a read and a refused write change nothing");
        ask("PUT", "/api/habits", None).await;
        assert_eq!(heard(), 1);
    }
}
