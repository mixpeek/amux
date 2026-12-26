//! `{"action":"tab"}`: the windows a worker's page opened, and moving between
//! them (integrations/browser_windows.rs says which are whose).

use super::browser::{action_audit_fields, connect_session, record_action_response, state_payload};
use crate::integrations::{browser as chrome, browser_windows as windows};
use crate::api::AppState;
use axum::{http::StatusCode, response::{IntoResponse, Response}, Json};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;

pub const HINT: &str = "the page opened a new window and you are still on the first page: {\"action\":\"tab\",\"tab\":\"new\"} goes to it";

/// The windows this page has opened since `mark`.
pub fn opened(target_id: &str, mark: u64) -> Vec<Value> {
    windows::with(|w| w.new_since(target_id, mark))
}

/// For `state`: the session's windows, when there is more than its one page.
pub fn listed(session: &str) -> Option<Value> {
    let on = chrome::bound_tab(session)?;
    let mine = windows::with(|w| w.windows_of(&on));
    (!mine.is_empty()).then(|| json!({ "on": on, "windows": windows::with(|w| mine.iter().map(|t| w.show(t)).collect::<Vec<_>>()),
        "hint": "{\"action\":\"tab\",\"tab\":\"<id>\"} goes to one, \"first\" back to the page that opened them" }))
}

/// Which of `family` (first page, then its windows, oldest first) `to` names.
fn pick(family: &[String], to: &str) -> Result<String, String> {
    let to = to.trim();
    let found: Vec<&String> = match to {
        "first" => family.first().into_iter().collect(),
        "new" | "newest" | "latest" => family.iter().skip(1).last().into_iter().collect(),
        id => family.iter().filter(|t| id.len() >= 4 && t.starts_with(id)).collect(),
    };
    match found[..] {
        [one] => Ok(one.clone()),
        [] if matches!(to, "new" | "newest" | "latest") => Err("the page has opened no window that is still open".into()),
        [] => Err(format!("{to:?} is not one of this page's tabs")),
        _ => Err(format!("{to:?} names more than one tab; give more of its id")),
    }
}

pub async fn act(state: &AppState, actor: Option<&str>, session: &str, to: &str) -> Response {
    let fail = |code: StatusCode, v: Value| (code, Json(v)).into_response();
    let page = match chrome::resolve_page(session, None).await {
        Ok(p) => p,
        Err(e) => return super::browser::driver_err(e),
    };
    // The standing connection hears of windows; a session's first verb may be this one.
    crate::integrations::browser_keeper::keep(&page.ws_url).await;
    let list = match chrome::page_tabs(page.cdp_port).await {
        Ok(l) => l,
        Err(e) => return fail(StatusCode::BAD_GATEWAY, json!({ "error": format!("{e:#}") })),
    };
    let open: HashSet<&str> = list.iter().filter_map(|t| t["id"].as_str()).collect();
    let mut family = windows::with(|w| w.family(&page.target_id));
    family.retain(|t| open.contains(t.as_str()));
    let shown = |on: &str| -> Vec<Value> {
        family.iter().filter_map(|id| list.iter().find(|t| t["id"] == json!(id))
            .map(|t| json!({ "tab": id, "url": t["url"], "title": t["title"], "on": id == on }))).collect()
    };
    if to.trim().is_empty() {
        return Json(json!({ "ok": true, "tabs": shown(&page.target_id) })).into_response();
    }
    let id = match pick(&family, to) {
        Ok(id) => id,
        Err(e) => return fail(StatusCode::NOT_FOUND, json!({ "error": e, "code": "no_such_tab", "tabs": shown(&page.target_id) })),
    };
    chrome::bind_tab(session, &id);
    chrome::touch_verb_for_session(session);
    tracing::info!(session, from = %page.target_id, to = %id, n_considered = family.len(), measured = true,
        verdict = "browser_window_switched", "the worker moved to another of its page's windows");
    let (now, mut cdp) = match connect_session(session, None).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    // A window just opened is blank, then loading: read it when it is there.
    for _ in 0..25 {
        let ready = cdp.eval("location.href!=='about:blank'&&document.readyState!=='loading'", 5).await;
        if ready.is_ok_and(|v| v == json!(true)) { break; }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let audit = action_audit_fields(&json!({ "action": "tab" }), &now.url);
    let reply = match state_payload(&mut cdp, session).await {
        Ok(mut v) => { v["tab"] = json!(id); Json(v).into_response() }
        Err(r) => r,
    };
    record_action_response(state, actor, session, audit, reply.status()).await;
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_is_named_by_id_newest_or_first_and_never_guessed() {
        let f: Vec<String> = ["AAAA1111", "BBBB1111", "BBBB2222"].iter().map(|s| s.to_string()).collect();
        assert_eq!(pick(&f, "new").unwrap(), "BBBB2222");
        assert_eq!(pick(&f, "first").unwrap(), "AAAA1111");
        assert_eq!(pick(&f, "BBBB1").unwrap(), "BBBB1111");
        assert!(pick(&f, "BBBB").unwrap_err().contains("more than one"));
        assert!(pick(&f, "CCCC").unwrap_err().contains("not one of"), "a peer's tab reads as unknown");
        assert!(pick(&f, "A").is_err(), "too short to mean one");
        assert!(pick(&f[..1], "new").unwrap_err().contains("no window"), "the first page is not a new window");
    }
}
