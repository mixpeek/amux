//! One switch for a server that has to be strict: `AMUX_SECURITY=strict` (docs/design/local-and-cloud.md).
//!
//! amux ships its protections able to report before they refuse (A11), each with a setting of its own, so a new
//! person on their own computer is asked nothing. A regulated customer wants all of them refusing. Strict is that: every
//! setting below that nobody has set takes its strict value ([`overlay`], applied where `server.env` is read, so the rules
//! for what wins and what is withdrawn are the ones every other setting has). A value set by hand wins, and is named as an
//! exception, never hidden under "on".
//!
//! `GET /api/security/posture` says what each line does now and what turning strict on would stop. `PUT` turns it on or
//! off, for the owner alone, with a fresh second factor where they have one. It is refused while the owner would lose
//! their way in. The owner's own credential still works under strict; section 4 of the design has what is left.

use super::{human_proof, mfa, AppState};
use axum::{extract::State, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::get, Json, Router};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const ENV: &str = "AMUX_SECURITY";

/// (setting, its strict value, what a person is told it does)
const LINES: &[(&str, &str, &str)] = &[
    ("AMUX_SSO_REQUIRED", "enforce", "Members sign in with their company account"),
    ("AMUX_MFA_POLICY", "required", "Everyone has a second factor"),
    ("AMUX_MFA_ENFORCE", "enforce", "Nobody gets in without it"),
    ("AMUX_MFA_STEP_UP", "enforce", "Risky changes ask for it again"),
    ("AMUX_LOOPBACK_TRUST", "enforce", "A program is not trusted for being on this machine"),
    ("AMUX_WORKER_IDENTITY", "enforce", "A worker proves which worker it is"),
    ("AMUX_SESSION_HOURS", "336", "An invite sign-in ends after two weeks unused"),
];

fn is_strict(v: Option<&str>) -> bool {
    v.is_some_and(|v| v.trim().trim_matches('"').eq_ignore_ascii_case("strict"))
}

/// Without a provider there is no company account to ask for, and asking would shut every member out. The second factor
/// covers them.
fn applies(key: &str, has: &dyn Fn(&str) -> bool) -> bool {
    key != "AMUX_SSO_REQUIRED" || has("AMUX_OIDC_ISSUER")
}

/// Give every unset line its strict value. `file` is `server.env` as read, `process` the process's environment, and
/// `ours` the marker naming what an earlier load put there: those are not somebody's choice, and counting them as one
/// would turn strict off and on again at every sweep.
pub(crate) fn overlay(file: &mut BTreeMap<String, String>, process: &BTreeMap<String, String>, ours: Option<&str>) {
    let ours: std::collections::BTreeSet<&str> = ours.unwrap_or("").split(',').map(str::trim).collect();
    let by_hand = |k: &str| process.get(k).filter(|_| !ours.contains(k));
    if !is_strict(by_hand(ENV).or_else(|| file.get(ENV)).map(String::as_str)) {
        return;
    }
    let set = |k: &str| [by_hand(k), file.get(k)].iter().flatten().any(|v| !v.trim().is_empty());
    let add: Vec<_> = LINES.iter().filter(|(k, _, _)| !set(k) && applies(k, &set)).map(|(k, v, _)| (k.to_string(), v.to_string())).collect();
    file.extend(add);
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/security/posture", get(read).put(change))
}

struct Facts {
    owner_credential: bool,
    owner_factor: bool,
    members: i64,
    members_without_factor: i64,
    local_callers: u64,
    unproven_workers: u64,
}

/// What stops strict from going on, and what would change for people when it does.
fn judge(f: &Facts) -> (Vec<String>, Vec<String>) {
    let (mut stop, mut tell) = (vec![], vec![]);
    if !f.owner_credential {
        stop.push("This server has no owner sign-in, so there is nobody it could keep letting in. Set one first.".into());
    } else if !f.owner_factor {
        stop.push("Set up your own second factor first. Without it you could not make a risky change, this one included.".into());
    }
    if f.members_without_factor > 0 {
        tell.push(format!("{} of {} members have no second factor. They are asked to set one up at their next visit.", f.members_without_factor, f.members));
    }
    if f.local_callers > 0 {
        tell.push(format!("{} requests since the last restart came from this machine with no credential. Those programs would be refused.", f.local_callers));
    }
    if f.unproven_workers > 0 {
        tell.push(format!("{} requests since the last restart named a worker without its token. Restart those workers first.", f.unproven_workers));
    }
    (stop, tell)
}

fn facts(state: &AppState) -> anyhow::Result<Facts> {
    let conn = state.store.read()?;
    let owner_credential = human_proof::owner_credential_configured();
    Ok(Facts {
        owner_credential,
        owner_factor: mfa::enrolled(&conn, "owner")?,
        members: conn.query_row("SELECT COUNT(*) FROM org_members WHERE role<>'owner'", [], |r| r.get(0))?,
        members_without_factor: {
            let mut st = conn.prepare("SELECT lower(email) FROM org_members WHERE role<>'owner'")?;
            let all = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            let mut n = 0;
            for e in all {
                if !mfa::enrolled(&conn, &format!("member:{e}"))? {
                    n += 1;
                }
            }
            n
        },
        local_callers: super::loopback_trust::counters::get(&super::loopback_trust::counters::WOULD_REFUSE),
        unproven_workers: super::worker_identity::counters::get(&super::worker_identity::counters::WOULD_REFUSE),
    })
}

/// Whether a line is as strict as strict asks. For a number of hours, fewer is stricter.
fn holds(key: &str, now: Option<&str>, want: &str) -> bool {
    if key == super::org_sessions::HOURS_ENV {
        let hours = |v: &str| v.parse::<i64>().ok().filter(|h| *h > 0);
        return now.and_then(hours).is_some_and(|n| hours(want).is_some_and(|w| n <= w));
    }
    now == Some(want)
}

fn posture(state: &AppState) -> anyhow::Result<Value> {
    let live = |k: &str| std::env::var(k).ok().map(|v| v.trim().trim_matches('"').to_ascii_lowercase()).filter(|v| !v.is_empty());
    let on = is_strict(live(ENV).as_deref());
    let f = facts(state)?;
    let (stop, tell) = judge(&f);
    let lines: Vec<Value> = LINES.iter().map(|(k, want, says)| {
        let now = live(k);
        let used = applies(k, &|x| live(x).is_some());
        json!({ "setting": k, "says": says, "strict_value": want, "now": now, "used": used, "holds": used && holds(k, now.as_deref(), want) })
    }).collect();
    let exceptions: Vec<&Value> = lines.iter().filter(|l| on && l["used"] == true && l["holds"] == false).collect();
    Ok(json!({
        "strict": on, "exceptions": exceptions, "lines": lines, "can_turn_on": stop.is_empty(), "stops": stop, "changes": tell,
        // Said here so that nobody reads "strict" as more than it is.
        "not_covered": ["The owner's own access token still works.", "A worker's credential lasts as long as the worker runs."],
        "measured": true, "n_considered": LINES.len(),
    }))
}

fn owner(headers: &HeaderMap) -> Option<Response> {
    if matches!(human_proof::proven(headers), Some(human_proof::Proven::Owner)) {
        return None;
    }
    Some((StatusCode::FORBIDDEN, Json(json!({ "error": "how strict this server is, is the owner's to see and to change", "code": "owner_only" }))).into_response())
}

fn failed(e: impl std::fmt::Display) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response()
}

async fn read(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(no) = owner(&headers) {
        return no;
    }
    match tokio::task::spawn_blocking(move || posture(&state)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => failed(e),
        Err(e) => failed(e),
    }
}

#[derive(serde::Deserialize)]
struct Change {
    strict: bool,
}

async fn change(State(state): State<AppState>, headers: HeaderMap, Json(c): Json<Change>) -> Response {
    if let Some(no) = owner(&headers) {
        return no;
    }
    let at = state.clone();
    let now = match tokio::task::spawn_blocking(move || posture(&at)).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return failed(e),
        Err(e) => return failed(e),
    };
    if c.strict && now["can_turn_on"] != true {
        tracing::info!(stops = %now["stops"], measured = true, n_considered = 1, verdict = "strict_refused", "strict security was asked for before the owner was ready for it");
        return (StatusCode::CONFLICT, Json(json!({ "error": now["stops"][0], "code": "not_ready", "stops": now["stops"] }))).into_response();
    }
    // Both ways ask again: whoever holds an open browser should not be the one to loosen it.
    let fresh = mfa::step_up_gate_with(&headers, "security.strict", mfa::Mode::Enforce, chrono::Utc::now().timestamp());
    if now["can_turn_on"] == true {
        if let Some(no) = fresh {
            return no;
        }
    }
    let home = super::settings::amux_home();
    if let Err(e) = super::settings::set_server_env_keys(&home, &[(ENV, if c.strict { "strict" } else { "" })]) {
        return failed(format!("not saved: {e}"));
    }
    // The same load every setting goes through, now and not at the next sweep.
    crate::config::ServerConfig::from_process_env();
    tracing::warn!(strict = c.strict, measured = true, n_considered = LINES.len(), verdict = "strict_changed", "the owner changed how strict this server is");
    match tokio::task::spawn_blocking(move || posture(&state)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => failed(e),
        Err(e) => failed(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: &[(&str, &str)]) -> BTreeMap<String, String> {
        v.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn a_new_server_is_asked_nothing_and_changed_in_nothing() {
        let mut f = map(&[("AMUX_X", "1")]);
        overlay(&mut f, &map(&[]), None);
        assert_eq!(f, map(&[("AMUX_X", "1")]));
    }

    #[test]
    fn strict_sets_what_is_unset_and_a_hand_made_value_wins() {
        let mut f = map(&[(ENV, "strict"), ("AMUX_OIDC_ISSUER", "https://id.example"), ("AMUX_MFA_STEP_UP", "report"), ("AMUX_MFA_POLICY", "")]);
        overlay(&mut f, &map(&[("AMUX_WORKER_IDENTITY", "report")]), None);
        assert_eq!(f["AMUX_SSO_REQUIRED"], "enforce");
        assert_eq!(f["AMUX_LOOPBACK_TRUST"], "enforce");
        assert_eq!(f["AMUX_MFA_POLICY"], "required", "an empty line is unset");
        assert_eq!(f["AMUX_MFA_STEP_UP"], "report", "set by hand in the file");
        assert!(!f.contains_key("AMUX_WORKER_IDENTITY"), "set by hand in the process, which wins");
    }

    #[test]
    fn a_shorter_sign_in_than_strict_asks_is_not_an_exception() {
        let h = |v| holds("AMUX_SESSION_HOURS", v, "336");
        assert!(h(Some("336")) && h(Some("12")));
        assert!(!h(Some("8760")) && !h(Some("0")) && !h(Some("soon")) && !h(None));
        assert!(holds("AMUX_MFA_POLICY", Some("required"), "required") && !holds("AMUX_MFA_POLICY", Some("off"), "required"));
    }

    #[test]
    fn without_a_provider_members_are_not_sent_to_one() {
        let mut f = map(&[(ENV, "\"Strict\"")]);
        overlay(&mut f, &map(&[]), None);
        assert!(!f.contains_key("AMUX_SSO_REQUIRED"));
        assert_eq!(f["AMUX_MFA_ENFORCE"], "enforce");
    }

    #[test]
    fn turning_it_off_withdraws_exactly_what_it_set() {
        let (none, live) = (map(&[]), |_: &str| true);
        let mut on = map(&[(ENV, "strict"), ("AMUX_MFA_STEP_UP", "report")]);
        overlay(&mut on, &none, None);
        let first = crate::config::plan_env(&on, true, &none, &|_| false, None);
        let mut off = map(&[("AMUX_MFA_STEP_UP", "report")]);
        overlay(&mut off, &none, None);
        let second = crate::config::plan_env(&off, true, &none, &live, Some(&first.marker));
        for k in ["AMUX_MFA_POLICY", "AMUX_MFA_ENFORCE", "AMUX_LOOPBACK_TRUST", "AMUX_WORKER_IDENTITY"] {
            assert!(second.unset.iter().any(|u| u == k), "{k} stayed on");
        }
        assert!(!second.unset.iter().any(|u| u == "AMUX_MFA_STEP_UP"), "the owner's own line is not theirs to remove");
    }

    #[test]
    fn a_second_load_does_not_take_its_own_work_for_the_owners() {
        let mut f = map(&[(ENV, "strict")]);
        overlay(&mut f, &map(&[]), None);
        let plan = crate::config::plan_env(&f, true, &map(&[]), &|_| false, None);
        // The next sweep: everything exported before is in the process, under the marker.
        let mut again = map(&[(ENV, "strict")]);
        overlay(&mut again, &plan.export, Some(&plan.marker));
        assert_eq!(again, f);
        assert!(crate::config::plan_env(&again, true, &plan.export, &|_| true, Some(&plan.marker)).unset.is_empty());
    }

    #[test]
    fn an_owner_who_would_be_shut_out_is_told_so() {
        let ok = Facts { owner_credential: true, owner_factor: true, members: 3, members_without_factor: 2, local_callers: 0, unproven_workers: 4 };
        let (stop, tell) = judge(&ok);
        assert!(stop.is_empty());
        assert_eq!(tell.len(), 2);
        assert!(tell[0].starts_with("2 of 3"));
        assert_eq!(judge(&Facts { owner_factor: false, ..ok }).0.len(), 1);
    }
}
