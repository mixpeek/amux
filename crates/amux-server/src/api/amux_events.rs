//! Harness events from code paths that hold no `AppState`: the scheduler's run
//! rows, file versions, the host guard, the land queue. Each one is written to
//! `session_events`, so the event dispatcher hands it to subscriptions and to
//! schedule triggers (`trigger_on` + `trigger_filter`) like any other event.
//!
//! Every type emitted here is described in `event_subs::MEANINGS` with its
//! fields in `event_subs::DECLARED_FIELDS`; `every_emitted_type_is_documented`
//! in event_subs fails the build when one is not.

use serde_json::Value;
use std::sync::OnceLock;

static STORE: OnceLock<crate::db::SharedStore> = OnceLock::new();

pub fn install_store(store: crate::db::SharedStore) {
    if STORE.set(store).is_err() {
        tracing::debug!("amux_events store already installed; keeping the first");
    }
}

/// True when an emit would be recorded. Callers that would run a query only
/// to build an event's fields check this first.
pub(crate) fn armed() -> bool {
    cfg!(test) || (STORE.get().is_some() && tokio::runtime::Handle::try_current().is_ok())
}

/// Record `etype` for `session` with `data`. Never blocks the caller: the
/// write is queued on the runtime. With no store or runtime (unit tests, a
/// CLI) it says so in the log instead of dropping the event silently.
pub(crate) fn emit(etype: &'static str, session: &str, data: Value) {
    debug_assert!(super::event_subs::meaning(etype).is_some(), "{etype} has no description in event_subs::MEANINGS");
    #[cfg(test)]
    SINK.with(|s| s.borrow_mut().push((etype.to_string(), session.to_string(), data.clone())));
    let (Some(store), Ok(rt)) = (STORE.get().cloned(), tokio::runtime::Handle::try_current()) else {
        tracing::debug!(target: "amux::events", etype, session, measured = false, n_considered = 1,
            verdict = "amux_event_unrecorded", "no store or runtime in this process, so the event was not recorded");
        return;
    };
    let session = session.to_string();
    let idem = format!("{etype}:{}", ulid::Ulid::new());
    tracing::info!(target: "amux::events", etype, session = %session, measured = true, n_considered = 1,
        verdict = "amux_event_emitted", "a harness event was recorded for subscriptions and schedule triggers");
    rt.spawn(async move {
        super::session_verbs::emit_event_store(&store, &session, etype, Some(data), Some(idem), "amux").await;
    });
}

/// `social.post.published` / `social.post.failed`. `verdict` is published,
/// failed or uncertain (a post that may be live); `origin` is api or queue.
#[allow(clippy::too_many_arguments)]
pub(crate) fn social_result(platform: &str, account: &str, worker: &str, post_id: &str, url: &str, verdict: &str, error: &str, origin: &str) {
    let etype = if verdict == "published" { "social.post.published" } else { "social.post.failed" };
    emit(etype, worker, serde_json::json!({
        "platform": platform, "account": account, "worker": worker, "post_id": post_id, "url": url,
        "verdict": verdict, "error": error, "origin": origin,
    }));
}

#[cfg(test)]
thread_local! {
    static SINK: std::cell::RefCell<Vec<(String, String, Value)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// What this thread emitted since the last call (tests only).
#[cfg(test)]
pub(crate) fn take_emitted() -> Vec<(String, String, Value)> {
    SINK.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_social_result_picks_its_type_from_the_verdict() {
        take_emitted();
        social_result("tiktok", "acct", "w", "123", "https://x", "published", "", "queue");
        social_result("threads", "acct", "w", "", "", "uncertain", "timeout", "queue");
        let got = take_emitted();
        assert_eq!(got[0].0, "social.post.published");
        assert_eq!(got[0].2["post_id"], "123");
        assert_eq!(got[1].0, "social.post.failed");
        assert_eq!(got[1].2["verdict"], "uncertain");
        assert_eq!(got[1].1, "w");
    }
}
