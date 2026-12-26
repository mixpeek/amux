//! The invariant checks themselves (AMUX-2622).
//!
//! EVERY check in here is derived from an incident that actually happened in
//! this repo, and each one tests the INVARIANT the incident revealed rather
//! than the implementation detail that broke (spec §29). The incident is named
//! in the doc comment so the next person can tell whether a "simplification"
//! would re-open it.
//!
//! Each check ships with a negative control at the bottom of this file: a test
//! that INJECTS the failure and asserts the check reports it. Per AMUX-2624, a
//! check that has never been demonstrated failing is not a valid health check —
//! this repo has shipped a green `if True:` fixture, a grep that could not
//! match, and a spin-catcher that ranked sleeping threads, all of which "passed".

use super::{InvariantResult, Status};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// 1. Route contract: every path a CLIENT calls must be mounted.
// ---------------------------------------------------------------------------

/// INCIDENT: `POST /api/workers/<n>/send` returned 405 after the Python
/// retirement while `/api/sessions/<n>/send` returned 200. The installed CLI
/// posts to the canonical spelling, so `amux send` degraded fleet-wide to raw
/// tmux keystroke injection — unstamped, unaudited, delivery unverified — and
/// two long inter-session messages were lost before a human noticed.
///
/// INVARIANT: a path that a shipped client (SPA or CLI) calls must resolve to a
/// mounted route. This is the check the spec names explicitly: "this should
/// have caught the /api/workers/<name>/send 405 before production".
///
/// Deliberately compares against the ROUTER'S OWN TABLE rather than a
/// hand-written expectation list, and normalises `{param}` segments, so adding
/// a caller without a route fails even if nobody remembers to update a fixture.
/// Paths the SPA calls that THIS SERVER NEVER OWNS — the cloud gateway answers
/// them, in front of this process, in the deployment where they exist at all.
///
/// NOT an environment branch (single-codebase rule): these are not served by
/// amux-server in cloud either, so the statement "this server does not own
/// them" is true everywhere and needs no `if IS_CLOUD`. Verified 2026-08-11
/// against cloud/gateway/gateway.py, which handles each one.
///
/// They are excluded because a failure list that can never reach zero stops
/// being read — the same reason the extractor refuses to guess a path. Seven
/// permanent rows would have trained everyone to skim past the real ones.
const GATEWAY_OWNED: &[&str] = &["/api/gateway/", "/api/stripe/", "/api/cloud-logout"];

/// An entry ending in `/` is a PREFIX (a whole family); one without is an EXACT
/// path. Applying prefix logic to both over-excluded — `/api/cloud-logout-extra`
/// matched `/api/cloud-logout` and would have been silently dropped from the
/// census. Caught by this function's own test, which is why it asserts the
/// near-misses and not just the hits: an exclusion list that swallows a sibling
/// hides exactly the work it was meant to make visible (ethos rule 1's
/// over-filtering corollary).
pub(crate) fn gateway_owned(path: &str) -> bool {
    GATEWAY_OWNED.iter().any(|p| {
        if let Some(prefix) = p.strip_suffix('/') {
            path == prefix || path.starts_with(p)
        } else {
            path == *p
        }
    })
}

/// Families whose ABSENCE is a documented product state with a GUARDED caller
/// (AMUX-3468). Entries are prefixes ending in `/`. The exclusion is
/// SELF-EXPIRING both ways: if the family gets mounted, the stale entry FAILS
/// the census naming itself for deletion; and if the guarded caller is ever
/// removed, the call site disappears from the census with it.
///
/// EMPTY SINCE 2026-08-27, and the way it emptied is the point. Its one entry
/// was `/api/tunnel/`, exempted because the python-era tunnel API was never
/// ported and `amux tunnel` preflighted `/api/tunnel/status` rather than
/// failing blind. c703c34b mounted that family — status answers 200 with
/// `ported:false`, start/stop answer an honest 501 — so the exemption went
/// stale, and the census did exactly what this doc-comment promised: it failed,
/// 62504 evaluations deep, naming itself for deletion (AMUX-3812). A guard that
/// describes its own retirement condition and then executes it is worth keeping
/// even with nothing in it.
///
/// The family is now MOUNTED but still not PORTED — the relay client is
/// unwritten and AMUX-2888 carries it. That is a capability gap, not a routing
/// one, and the census is the wrong instrument for it: these routes exist and
/// answer honestly, which is all this invariant asks.
const CALLER_GUARDED_ABSENT: &[&str] = &[];

/// AF-453. `route.callers_have_routes` asks whether a route EXISTS. Nothing in
/// this repo asked whether a mounted route ANSWERS, and the gap had a live
/// specimen: `GET /api/workers/{id}` is in ROUTE_TABLE with GET/PATCH/DELETE,
/// and returned 2xx for 0 of 15 calls over 14 days while 0 of 12 probed lanes
/// resolved. The existence check passes it, correctly and uselessly.
///
/// GRANULARITY IS THE WHOLE CHECK, and the first version of this got it wrong.
/// Aggregated by FAMILY, `/api/workers` reports 4,016 of 4,394 succeeding, which
/// is healthy, because `/api/workers/{id}/<verb>` is 4,006/4,368 and drowns
/// `/api/workers/{id}` at 1/17. A family-level version of this check reports the
/// fleet clean and misses the one defect it was written for. Group by ROUTE
/// SHAPE (`normalize_target_verb`), never by family.
///
/// WHAT A PASS DOES NOT MEAN. Four blind spots, published in the evidence of
/// every result rather than left for a reader to rediscover (ethos rule 4),
/// because "no findings" from this check means "no mounted route failed loudly
/// enough, often enough, with a status", not "every mounted route answers":
///
///   1. n >= 10. A mounted route failing 9 times in the window is invisible.
///   2. Never-called routes are invisible. 23 `/api` families had zero calls in
///      the 14-day window that produced this check.
///   3. A route answering 2xx for one input and failing every other stays above
///      the threshold at low n.
///   4. THE REAL ONE: this keys on STATUS. A route returning 200 with an error
///      body passes it, and 1,646,523 2xx `/api` rows in the window are not
///      inspected for that shape by anything.
const MOUNTED_ANSWERS_BLIND_SPOTS: &[&str] = &[
    "n >= 10: a mounted route failing fewer times in the window is invisible",
    "never-called routes are invisible — this reads the request log, not the route table",
    "a route answering 2xx for one input and failing the rest can stay above the threshold at low n",
    "keys on STATUS ONLY: a route returning 200 with an error body passes this check",
    "a route whose CORRECT answer is a refusal (an authorization gate returning 4xx by \
     design) has 0% 2xx and is reported here as not answering — read the 4xx/5xx split \
     in the evidence before calling it broken",
    "a 503 from a route fronting an OPTIONAL daemon is an ANSWER, not a failure. Those \
     shapes are named in OPTIONAL_DEPENDENCY_ROUTES and appear under `dependency_down` \
     in the evidence rather than as findings — the daemon being down is still true and \
     still published, it is just not this invariant's business",
    "A FINDING DOES NOT SELF-HEAL WITHIN THE WINDOW. This reads a window of days (a \
     week by default), so a burst of failures on day one holds a shape failing for the rest, and \
     a fix dilutes it only if something keeps calling the path. Read `last_seen_age_h` \
     before treating a finding as live: 12 calls to /api/board-lifecycle/ on 2026-09-15 \
     pinned that shape until 09-29 no matter what shipped, and AMUX-4674 read the \
     result as 'has not self-healed'",
];

/// One (method, route-shape) group from the request log. `shape` must come from
/// `normalize_target_verb`, not `family` — see the granularity note above.
#[derive(Debug, Clone, Default)]
pub struct RouteOutcomeRow {
    pub method: String,
    pub shape: String,
    pub n: i64,
    pub ok: i64,
    /// 3xx: the route ANSWERED and sent the caller somewhere else (AMUX-4753).
    ///
    /// Counted as answering, which `ok` alone cannot express. A route whose
    /// correct behaviour is a redirect — `/api/_clear_sw`, an owner-session
    /// bootstrap, anything that 308s a legacy spelling to its canonical one —
    /// has 0% 2xx and is doing its job. Before this existed, shipping such a
    /// route made this invariant fail permanently, so the check punished the
    /// fix.
    pub redirect: i64,
    /// 4xx: the route ANSWERED and refused. Carried separately because "0% 2xx"
    /// cannot tell a working authorization gate from a dead route, and this
    /// check reported `POST /api/email/reply 0/12 2xx` as a failure while all
    /// 12 were 403s from the external-email gate doing exactly its job
    /// (`external_email_allowed` is false for all 132 sessions, deliberately).
    pub client_err: i64,
    /// 5xx: the route failed, EXCEPT for the case `unavailable` carves out.
    ///
    /// This used to read "the half that is never correct-by-design", and
    /// AMUX-4545 is the counterexample that had been open for two days:
    /// `GET /api/torrents` was 46 of 46 5xx, every one a 503 from
    /// `aria2_down()` naming the daemon and handing back the command to start
    /// it. The handler had no defect and unmounting a working route would have
    /// been worse. A 5xx is not self-evidently a fault.
    pub server_err: i64,
    /// 503 specifically, a SUBSET of `server_err`.
    ///
    /// Carried apart because 503 is the only status a handler picks to say "a
    /// thing I depend on is not there", and because the distinction cannot be
    /// recovered later: `server_err` alone cannot tell `aria2_down()` from a
    /// panic. See `OPTIONAL_DEPENDENCY_ROUTES` for what is done with it, which
    /// is deliberately narrow.
    pub unavailable: i64,
    /// Unix seconds of the most recent call in this group, or `None` when the
    /// producer did not measure it (AMUX-4753).
    ///
    /// WITHOUT THIS A READER CANNOT TELL A LIVE FAULT FROM A HEALED ONE. The
    /// window is fourteen days, so a burst of failures on day one holds a shape
    /// failing for the remaining thirteen, and nothing dilutes it if the client
    /// that produced the burst has since stopped calling. The live specimen is
    /// this field's own card: 12 bad calls to `/api/board-lifecycle/` on
    /// 2026-09-15 pinned that shape until 09-29 regardless of any fix, and
    /// AMUX-4674 read the result as "has not self-healed".
    ///
    /// `None`, never 0.0. A zero would render as an age of decades and read as
    /// a measurement rather than an absence.
    pub last_seen: Option<f64>,
}

/// Routes that front an OPTIONAL external process, with the process named.
///
/// A 503 here means the daemon is not running, which is a state this box is
/// allowed to be in: nobody is required to run aria2c. The route answers, says
/// exactly what is missing and how to start it, and there is no change to the
/// handler that would make this invariant pass. That is ethos rule 3, a
/// constraint with no truthful path, and the fix belongs in the instrument.
///
/// DELIBERATELY A LIST AND NOT A RULE ABOUT 503. amux returns 503 from 60-odd
/// call sites across a dozen modules, and most of them ARE faults worth
/// failing on: `board.rs` answering 503 means the store is unreachable. A
/// blanket "503 is a refusal" would retire this check's whole 5xx half to fix
/// one route.
///
/// The exemption is narrow in the other direction too. It applies only when
/// EVERY 5xx on the shape is a 503; a declared route that starts returning 500
/// still fails, which is the mutation that keeps this honest.
const OPTIONAL_DEPENDENCY_ROUTES: &[(&str, &str, &str)] = &[("GET", "/api/torrents", "aria2c")];

/// The daemon this shape depends on, if it is one of the declared few.
fn optional_dependency_for(method: &str, shape: &str) -> Option<&'static str> {
    OPTIONAL_DEPENDENCY_ROUTES
        .iter()
        .find(|(m, s, _)| *m == method && *s == shape)
        .map(|(_, _, daemon)| *daemon)
}

/// Routes whose CORRECT answer is often a refusal, with what refuses (AF-1072).
///
/// For these a 4xx counts as answering. `POST /api/browser/complete-order` is
/// the vault's form fill: it refuses a page with no fillable payment field
/// (422) and an order above the owner's approved limit (403), and every call
/// that reached a fillable form answered 200. It read 2/20 answered (2 2xx, 12
/// 4xx, 6 5xx) and was filed twice (AMUX-6252, AF-1072) with no handler change
/// that could clear it: ethos rule 3, so the instrument moves.
///
/// A LIST, for the reason `OPTIONAL_DEPENDENCY_ROUTES` is one: most 4xx-heavy
/// shapes are callers getting a request wrong, and a blanket rule would retire
/// that half of the check. Only the 4xx are forgiven; a declared route's 5xx
/// still fail it.
const REFUSAL_ROUTES: &[(&str, &str, &str)] = &[
    (
        "POST",
        "/api/browser/complete-order",
        "the vault refuses an unfillable page (422) and an order above the approved limit (403)",
    ),
    // AF-1140: an external send waits for the owner (403 approval_required). All
    // 48 logged 4xx on these two are that hold, and reply read 2/23 answered.
    ("POST", "/api/email/reply", "an external reply is held for the owner's approval (403)"),
    ("POST", "/api/email/send", "an external send is held for the owner's approval (403)"),
];

/// Is this shape one whose 4xx are answers?
fn refuses_by_design(r: &RouteOutcomeRow) -> bool {
    REFUSAL_ROUTES.iter().any(|(m, s, _)| *m == r.method && *s == r.shape)
}

/// Minimum calls before a shape is judged at all. Named rather than inlined so
/// blind spot 1 and the code cannot drift apart.
const MOUNTED_ANSWERS_MIN_N: i64 = 10;
/// A shape is "not answering" below this answered percentage.
const MOUNTED_ANSWERS_MAX_OK_PCT: i64 = 10;

/// Did this route ANSWER, rather than only succeed (AMUX-4753)?
///
/// 2xx plus 3xx. The question this check asks is whether a mounted route
/// responds at all, and a redirect is a response: the caller is told where to
/// go and gets there. Counting only 2xx meant that shipping a route whose right
/// answer is a redirect made this invariant fail forever, which is a check
/// punishing the fix rather than the fault.
///
/// One function rather than `r.ok + r.redirect` at each site: the threshold
/// test appears three times (the dependency-down census, the judge loop, and
/// the tests), and three spellings of one predicate is how the census and the
/// verdict come to disagree about the same row.
fn answered(r: &RouteOutcomeRow) -> i64 {
    r.ok + r.redirect + if refuses_by_design(r) { r.client_err } else { 0 }
}

/// Below the answering threshold, on the same definition everywhere.
fn under_threshold(r: &RouteOutcomeRow) -> bool {
    answered(r) * 100 <= r.n * MOUNTED_ANSWERS_MAX_OK_PCT
}

/// Hours since the last call in a group, or `None` when the producer supplied
/// no recency. Rounded to one decimal: the reader's question is "today or last
/// week", and a full float would imply a precision the 14-day window does not
/// have.
fn last_seen_age_h(r: &RouteOutcomeRow) -> Option<f64> {
    let last = r.last_seen?;
    let age = (crate::config::now_f64() - last) / 3600.0;
    Some((age.max(0.0) * 10.0).round() / 10.0)
}

pub fn mounted_routes_answer(
    rows: &[RouteOutcomeRow],
    mounted: &[(&str, &[&str])],
) -> Vec<InvariantResult> {
    const ID: &str = "route.mounted_routes_answer";
    // The empty-probe trap, same one `route.callers_have_routes` guards: a log
    // that yielded nothing reports the identical silence to a fleet where every
    // mounted route answers. Say which happened.
    if rows.is_empty() {
        return vec![InvariantResult::unknown(
            ID,
            "no request-log groups in the window — the probe did not run, which is not \
             the same as every mounted route answering",
        )];
    }
    let considered: i64 = rows.len() as i64;
    let judged: Vec<&RouteOutcomeRow> = rows
        .iter()
        .filter(|r| r.n >= MOUNTED_ANSWERS_MIN_N)
        .collect();
    // n_considered BESIDE the answer (ethos rule 4): a zero here is only
    // meaningful next to how many shapes cleared the threshold to produce it.
    // EXEMPT AND PUBLISHED, in that order. Collected before the loop's verdict
    // so both arms carry it: a daemon being down is a fact a reader wants
    // whether or not anything else failed, and an exemption nobody can see is
    // the confident-zero shape this file exists to stop.
    let dependency_down: Vec<serde_json::Value> = judged
        .iter()
        .filter(|r| under_threshold(r))
        .filter_map(|r| {
            let daemon = optional_dependency_for(&r.method, &r.shape)?;
            (r.unavailable > 0 && r.server_err == r.unavailable).then(|| {
                serde_json::json!({
                    "route": format!("{} {}", r.method, r.shape),
                    "daemon": daemon,
                    "n": r.n,
                    "unavailable_503": r.unavailable,
                    "note": format!(
                        "{daemon} is not running. The route ANSWERED, with a 503 naming the \
                         daemon and the command to start it, so there is no route defect here."
                    ),
                })
            })
        })
        .collect();
    let ev = |extra: serde_json::Value| -> serde_json::Value {
        serde_json::json!({
            "measured": true,
            "n_considered": considered,
            "n_judged": judged.len(),
            "min_n": MOUNTED_ANSWERS_MIN_N,
            "max_ok_pct": MOUNTED_ANSWERS_MAX_OK_PCT,
            "blind_spots": MOUNTED_ANSWERS_BLIND_SPOTS,
            "dependency_down": dependency_down,
            // Published so the forgiven 4xx are visible on a pass too.
            "refusal_routes": REFUSAL_ROUTES.iter().map(|(m, s, why)| serde_json::json!({"route": format!("{m} {s}"), "why": why})).collect::<Vec<_>>(),
            "detail": extra,
        })
    };
    let mut out = Vec::new();
    let mut failed = 0usize;
    for r in &judged {
        if !under_threshold(r) {
            continue; // answering well enough
        }
        // MOUNTED filter. An unmounted path failing is a client guessing a URL,
        // which /api/logs/analyze already reports as a 404 group with
        // nearest_routes. This check is only about routes that DO exist.
        if !matches!(
            match_route_full(mounted, &r.method, &r.shape),
            RouteMatch::Ok
        ) {
            continue;
        }
        // The declared optional-dependency case, and ONLY when every 5xx on the
        // shape is a 503. A declared route returning a 500 still fails here.
        if optional_dependency_for(&r.method, &r.shape).is_some()
            && r.unavailable > 0
            && r.server_err == r.unavailable
        {
            continue;
        }
        failed += 1;
        // WHEN, beside WHETHER (AMUX-4753). The window is fourteen days, so a
        // burst on day one holds a shape failing for the remaining thirteen and
        // no fix can dilute it if nothing calls the path anymore. Without an age
        // here a reader cannot tell that from a route failing right now, and
        // AMUX-4674 read exactly this shape as "has not self-healed".
        let age_h = last_seen_age_h(r);
        // "last CALLED", not "last failed". The number is the newest call in the
        // group whatever its status, and that is the question a reader has here:
        // a shape still taking traffic can dilute an old burst, a silent one
        // cannot. Seen live within an hour of shipping the first wording, `, last
        // 0h ago` sat beside a FAIL whose most recent call had SUCCEEDED, and it
        // reads as "it failed 0h ago" — the exact misreading this card is about.
        let recency = match age_h {
            Some(h) => format!(", last called {h}h ago"),
            None => String::new(),
        };
        out.push(
            InvariantResult::fail(
                ID,
                format!(
                    "a route in ROUTE_TABLE answers (2xx or 3xx) for more than {}% of its calls",
                    MOUNTED_ANSWERS_MAX_OK_PCT
                ),
                // The SPLIT beside the count, not the count alone. A reader
                // seeing "0/12 2xx" concludes the route is dead; seeing
                // "0/12 2xx (12 4xx, 0 5xx)" can ask whether refusing is the
                // job. Naming what should appear BESIDE the answer is the
                // whole of ethos rule 4.
                format!(
                    "{} {} — {}/{} answered ({} 2xx, {} 3xx, {} 4xx, {} 5xx){}",
                    r.method,
                    r.shape,
                    answered(r),
                    r.n,
                    r.ok,
                    r.redirect,
                    r.client_err,
                    r.server_err,
                    recency
                ),
            )
            .entity(format!("{} {}", r.method, r.shape))
            .evidence(ev(serde_json::json!({
                "n": r.n,
                "ok": r.ok,
                "answered": answered(r),
                "redirect_3xx": r.redirect,
                "client_err_4xx": r.client_err,
                "server_err_5xx": r.server_err,
                "unavailable_503": r.unavailable,
                "refusal_shaped": r.server_err == 0 && r.client_err > 0,
                // null means the producer did not measure recency, which is not
                // the same as "called just now".
                "last_seen_age_h": age_h,
            }))),
        );
    }
    if failed == 0 {
        out.push(InvariantResult::pass(ID).evidence(ev(serde_json::json!({
            "means": "no MOUNTED route failed loudly enough, often enough, with a status — \
                      see blind_spots; this is not 'every mounted route answers'"
        }))));
    }
    out
}

pub fn route_callers_have_routes(
    mounted: &[(&str, &[&str])],
    callers: &[CallerPath],
) -> Vec<InvariantResult> {
    route_callers_have_routes_with(mounted, callers, CALLER_GUARDED_ABSENT)
}

/// The same census with the exempt list INJECTED (AMUX-3812).
///
/// The negative control for the self-expiring exemption used to read the live
/// `CALLER_GUARDED_ABSENT` and hardcode `/api/tunnel/` as its fixture. When that
/// entry retired — because the family got mounted, exactly as designed — the
/// test went red, and it went red about production DATA rather than about the
/// behaviour it exists to pin. A control that breaks when an unrelated constant
/// changes is not testing the mechanism.
pub fn route_callers_have_routes_with(
    mounted: &[(&str, &[&str])],
    callers: &[CallerPath],
    guarded_absent: &[&str],
) -> Vec<InvariantResult> {
    const ID: &str = "route.callers_have_routes";
    if callers.is_empty() {
        // An extractor that found nothing is broken, not vindicated. This is
        // the empty-grep trap: a probe that could not match reports the same
        // silence as a system with no problems.
        return vec![InvariantResult::unknown(
            ID,
            "no client call sites extracted — the extractor is broken, not the fleet clean",
        )];
    }
    let mut out = Vec::new();
    for c in callers {
        if gateway_owned(&c.path) {
            continue;
        }
        let mut verdict = if c.interpolated {
            match_prefix(mounted, &c.method, &c.path)
        } else {
            match_route_full(mounted, &c.method, &c.path)
        };
        // The verb was DEFAULTED, not observed: `const url = API + '/api/x';
        // ... fetch(url, {method:'POST'})` puts the literal outside the URL's
        // own statement. Asserting the default would file a 405 against a call
        // that never makes it — which is what `GET /api/dictate` was, while the
        // real call is a POST five lines down. Path existence is still checked;
        // only the method claim is withheld.
        if !c.method_known {
            if let RouteMatch::MethodNotAllowed(_) = verdict {
                verdict = RouteMatch::Ok;
            }
        }
        // Documented-absent family with a guarded caller: Missing is the
        // EXPECTED state and passes with the license named; anything else
        // (the family got mounted, or a verb mismatch) means the exclusion
        // is STALE and must fail so the entry gets deleted.
        if guarded_absent.iter().any(|p| c.path.starts_with(p)) {
            match verdict {
                RouteMatch::Missing => {
                    out.push(InvariantResult::pass(ID).entity(format!("{} {}", c.method, c.path)));
                }
                _ => out.push(
                    InvariantResult::fail(
                        ID,
                        format!(
                            "{} stays in CALLER_GUARDED_ABSENT only while unrouted",
                            c.path
                        ),
                        format!(
                            "{} now has a mounted route — the CALLER_GUARDED_ABSENT entry is \
                             STALE; delete it so the census guards this family again",
                            c.path
                        ),
                    )
                    .entity(format!("{} {}", c.method, c.path)),
                ),
            }
            continue;
        }
        match verdict {
            RouteMatch::Missing => out.push(
                InvariantResult::fail(
                    ID,
                    format!("{} {} is mounted", c.method, c.path),
                    "no route matches this path".to_string(),
                )
                .entity(format!("{} {}", c.method, c.path))
                .evidence(json!({
                    "caller": c.source, "method": c.method, "path": c.path,
                    "class": "route-missing",
                    "why_it_matters": "the client calls this; a 404/405 here is a silent \
                                       capability loss unless the client fails loudly",
                })),
            ),
            RouteMatch::MethodNotAllowed(allowed) => out.push(
                InvariantResult::fail(
                    ID,
                    format!("{} allowed on {}", c.method, c.path),
                    // SAY WHICH SOURCE DISAGREES (AMUX-5035). `mounted` is
                    // `request_log::ROUTE_TABLE`, a hand-maintained inventory,
                    // NOT the live axum router. So "would 405" is a prediction
                    // this check cannot make: measured 2026-09-23, a4e721cd
                    // registered `.route("/draft", post(draft))` and its client
                    // call in one commit and did not update ROUTE_TABLE. A real
                    // POST matched and served; the inventory was stale, and the
                    // card said the caller would 405. Both facts matter and
                    // they are different faults, so the line names the one it
                    // actually measured.
                    format!(
                        "the declared route inventory lists only {allowed:?} for this path, \
                         so {} is either unrouted or missing from ROUTE_TABLE — check the \
                         router before assuming a 405",
                        c.method
                    ),
                )
                .entity(format!("{} {}", c.method, c.path))
                .evidence(json!({
                    "caller": c.source, "method": c.method, "path": c.path,
                    "allowed": allowed, "class": "verb-missing",
                    "incident": "amux send -> /api/workers/<n>/send 405 -> raw tmux fallback",
                })),
            ),
            RouteMatch::Ok => {
                out.push(InvariantResult::pass(ID).entity(format!("{} {}", c.method, c.path)))
            }
        }
    }
    out
}

/// A path a shipped client actually calls.
#[derive(Debug, Clone)]
pub struct CallerPath {
    pub method: String,
    pub path: String,
    /// Where it was found — "spa:app.js" / "cli:amux". Carried so a failure
    /// names the file to fix rather than just the path.
    pub source: String,
    /// The literal was followed by concatenation/interpolation, so `path` is a
    /// PREFIX, not the whole request path (`'/api/board/' + id`).
    ///
    /// This distinction is the difference between a usable check and an ignored
    /// one. Treating a prefix as an exact path produced 86 false failures on
    /// the first live run — every `/api/board/<id>` DELETE reported as "DELETE
    /// not allowed on /api/board" — which is precisely the cry-wolf outcome the
    /// module docs warn about. A prefix is satisfied when SOME mounted route
    /// lives under it with the right method.
    pub interpolated: bool,
    /// False when no method literal was found in the call's own statement, so
    /// `method` is the GET DEFAULT rather than something observed. A guessed
    /// verb produces a phantom 405 exactly the way a guessed path produces a
    /// phantom 404 — see the extractor's own note about not guessing paths.
    pub method_known: bool,
}

#[derive(Debug, PartialEq)]
enum RouteMatch {
    Ok,
    MethodNotAllowed(Vec<String>),
    Missing,
}

/// Segment-wise pattern match, with axum's semantics: `{name}` matches exactly
/// one segment, `{*rest}` matches the remainder.
///
/// Segment-wise and NOT substring, deliberately. A prefix matcher would report
/// `/api/workers/x/send` as covered by `/api/workers` — a false pass that would
/// let this entire check exist and still miss the incident it was built for.
/// `a_prefix_does_not_count_as_a_match` pins that.
fn segments_match(pat: &[&str], want: &[&str]) -> bool {
    let mut i = 0;
    while i < pat.len() {
        let p = pat[i];
        if p.starts_with("{*") {
            // wildcard tail: must have at least one segment left to consume
            return want.len() > i;
        }
        if i >= want.len() {
            return false;
        }
        if p.starts_with('{') {
            i += 1;
            continue; // one-segment param
        }
        if p != want[i] {
            return false;
        }
        i += 1;
    }
    pat.len() == want.len()
}

/// Resolve a concrete (method, path) against the mounted table.
///
/// Distinguishes Missing from MethodNotAllowed because the two have different
/// fixes — mount the route vs add the verb — and the incident that motivated
/// this check was the SECOND kind, which a boolean "is it routed" would have
/// called healthy.
/// Resolve an INTERPOLATED caller prefix: `'/api/board/' + id` can only be
/// checked as "does some route live under /api/board with this method".
///
/// Weaker than the exact match on purpose, and the weakness is the point: an
/// exact check on a prefix is not a stricter check, it is a WRONG one, and its
/// failures are noise that gets the whole monitor ignored. Exact literals still
/// go through `match_route_full`, so the /api/workers/<n>/send class — a fully
/// literal path in the CLI — keeps its precision.
fn match_prefix(mounted: &[(&str, &[&str])], method: &str, prefix: &str) -> RouteMatch {
    let want: Vec<&str> = prefix.trim_matches('/').split('/').collect();
    let mut method_seen: Option<Vec<String>> = None;
    for (pat, methods) in mounted {
        let pv: Vec<&str> = pat.trim_matches('/').split('/').collect();
        // The mounted route must be AT or BELOW the prefix: every literal
        // segment of the prefix has to line up with the pattern.
        if pv.len() < want.len() {
            continue;
        }
        let aligned = want.iter().enumerate().all(|(i, w)| {
            let p = pv[i];
            p.starts_with('{') || p == *w
        });
        if !aligned {
            continue;
        }
        if methods.contains(&"*") || methods.iter().any(|m| m.eq_ignore_ascii_case(method)) {
            return RouteMatch::Ok;
        }
        method_seen = Some(methods.iter().map(|s| s.to_string()).collect());
    }
    match method_seen {
        Some(a) => RouteMatch::MethodNotAllowed(a),
        None => RouteMatch::Missing,
    }
}

fn match_route_full(mounted: &[(&str, &[&str])], method: &str, path: &str) -> RouteMatch {
    let want: Vec<&str> = path.trim_matches('/').split('/').collect();
    let mut allowed_seen: Option<Vec<String>> = None;
    for (pat, methods) in mounted {
        let pv: Vec<&str> = pat.trim_matches('/').split('/').collect();
        if !segments_match(&pv, &want) {
            continue;
        }
        if methods.contains(&"*") || methods.iter().any(|m| m.eq_ignore_ascii_case(method)) {
            return RouteMatch::Ok;
        }
        allowed_seen = Some(methods.iter().map(|s| s.to_string()).collect());
    }
    match allowed_seen {
        Some(a) => RouteMatch::MethodNotAllowed(a),
        None => RouteMatch::Missing,
    }
}

// ---------------------------------------------------------------------------
// 2. Config provenance: a configured value must reach the process.
// ---------------------------------------------------------------------------

/// INCIDENT: `~/.amux/server.env` held flags that never reached
/// `std::env::var`, so every consumer read the default and the configuration
/// was silently dead ("server.env actually setdefaults into the process env —
/// flags read via std::env::var were silently dead").
///
/// INVARIANT: for every key in server.env, the process env agrees. Spec §14:
/// "this would have caught values existing in server.env but not reaching
/// std::env::var".
///
/// Values are never emitted — only key names and an agree/differ verdict — so
/// this is safe to expose on a health endpoint. server.env is the one place
/// credential VALUES live.
/// NO TWO LANES MAY SHARE A CLAUDE CONVERSATION (AMUX-1730 / AMUX-2819).
///
/// Two sessions pointed at one `cc_conversation_id` both RESUME it, so a message
/// steered to one surfaces in the other, and work done by one is attributed to
/// the other. It is not theoretical: on 2026-08-10 a fleet scan found two such
/// pairs among 101 lanes —
///     f035d084…  mixpeek-general + mixpeek-frustrations   (BOTH RUNNING)
///     a2f88163…  ts-gke + ts-troubleshooting
/// and the only reason anyone noticed is that a pane title rendered the wrong
/// worker's name. Nothing else reported it.
///
/// The WRITE path is already guarded — `conversation_owned_by_other` gates the
/// single writer of `cc_conversation_id` and both adoption sites — so this
/// check is not redundant with it: the guard prevents NEW cross-links and is
/// blind to the ones already on disk, which is the whole reason these two
/// survived. A guard that cannot see existing damage needs a detector beside
/// it, not a stronger version of itself.
///
/// Pure over (session, conversation) pairs so the real specimen is the test
/// corpus rather than a fixture.
/// `StartInterval` in com.amux.server-rs-builder.plist. Named here rather than
/// spelled at the call site so the threshold and the cadence it is a multiple
/// of cannot drift apart.
pub const BUILDER_INTERVAL_S: f64 = 60.0;

/// How many missed cycles before the deploy path is reported stalled. See
/// [`builder_has_ticked_recently`] for why this is loose rather than tight.
pub const BUILDER_MAX_INTERVALS: f64 = 10.0;

/// The deploy path is still ticking (AMUX-4809).
///
/// launchd stopped firing `com.amux.server-rs-builder` for 59 consecutive
/// 60-second cycles on 2026-09-18 (12:06 to 13:05), verified by a controlled
/// test rather than a single read. It recovered on its own about an hour later
/// and the cause was never established; the usual probes cannot establish it,
/// because `launchctl list` and `launchctl print` return nothing for this label
/// AND for `com.amux.server-rs`, which was definitely running at the time. A
/// probe that answers identically for a known-running agent cannot produce a
/// positive, so it is not evidence either way.
///
/// NOTHING NOTICED, and that is what this check is for. The log simply stopped,
/// `/health`'s `commit` quietly stopped moving, and the gap was found by a human
/// wondering whether a fix was live. Every commit by every lane silently stopped
/// deploying for an hour.
///
/// PURE, taking the measured age rather than reading the clock, so both arms are
/// testable without a filesystem or a stale builder. The caller stats the log.
///
/// `None` means the age could not be measured, and that reports
/// [`Status::Unknown`] with a reason, never a pass. This module's first
/// principle is that "a probe that could not run reports Unknown, never a
/// cheerful pass", and a silent empty result would be worse still: an
/// unexplained absence is indistinguishable from a check nobody wrote.
///
/// THRESHOLD IS DELIBERATELY LOOSE. The card suggested "a couple of intervals",
/// but the builder writes its log around a cargo build that can run for minutes
/// without emitting a line, so a 2-interval threshold would fire on healthy long
/// builds. At 10 intervals this still catches the 59-cycle outage in a sixth of
/// the time it actually took to notice, and a check that cries wolf gets muted,
/// which is the failure mode that leaves the next outage silent again.
/// How far the SERVED build is behind the repo (AMUX-4957).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployLag {
    pub served: String,
    pub origin_head: String,
    pub behind: i64,
    /// How long origin/main has been AHEAD of the served commit. Derived from
    /// git rather than from a process-local timer, so it survives a server
    /// restart — and a restart is exactly what a deploy causes, which would
    /// reset a timer at the worst possible moment.
    ///
    /// AMUX-4977: this used to be the COMMITTER TIMESTAMP of the oldest
    /// unserved commit, which is a different quantity and produced a false
    /// outage. A batch that reaches origin/main later than it was authored — a
    /// blocked push, a merged long-lived branch, a rebase preserving committer
    /// dates, an offline lane pushing a backlog — arrives already "aged" past
    /// the threshold and reports a deploy stall on landing. Measured
    /// 2026-09-23: origin/main moved at 07:52:20, the builder began building
    /// 15s later, and this check failed at 07:52:56 against a 1800s threshold,
    /// because the oldest unserved commit had been written 70 minutes earlier
    /// while its push was blocked. There was no stall.
    ///
    /// It is now dated from the reflog of origin/main, which records ARRIVAL
    /// and is equally on-disk, so the restart-immunity above is kept.
    pub oldest_unserved_age_s: i64,
    /// Which clock produced `oldest_unserved_age_s`. Published in the evidence
    /// so a fallback to committer time is visible rather than silent — the
    /// fallback reintroduces the bug above, and a reader must be able to see
    /// that it happened.
    pub age_source: String,
    /// Why the builder is not moving, from the activation gate's state file
    /// (`~/.amux/activation-gate.json`), when the gate is HOLDING: no recent
    /// main commit passed CI, so there was nothing to deploy. None when the
    /// gate is not holding or its file is unreadable.
    ///
    /// 2026-10-24: this check failed for 27 hours with the server 73 commits
    /// behind, and its text sent the reader to the builder log. The builder
    /// was fine. main was red, and the fix was in CI, not in the builder.
    pub gate_hold: Option<String>,
    /// How long the activation gate's green TARGET has been waiting for the
    /// builder, when that target is not the served commit ([`target_wait_s`]).
    /// None when the gate names no target, names the served commit, or its
    /// file predates `target_since`.
    ///
    /// AF-1055: `oldest_unserved_age_s` starts when origin/main moves, so it
    /// counts CI's time too. On 2026-10-30 main moved past 219050158 at 07:14,
    /// its tip went red and the next commits sat pending; 2cedcd642 turned
    /// green at 07:46 and the builder started it at 07:47. The tick at 07:45
    /// failed with 1849 s and blamed the builder, which had had nothing green
    /// to ship for all but a minute of it.
    pub target_wait_s: Option<i64>,
    /// A build newer than the served one is INSTALLED and the server has not
    /// restarted onto it yet (AF-1028). The builder installs, then the server
    /// re-execs; in between, /health still names the old commit. On
    /// 2026-10-29 the 262909fcc install landed at 23:09:37, the restart at
    /// 23:11:13, and the tick at 23:10:23 failed with a 1814 s lag against
    /// 1800 s, filing a card for a deploy that was seconds from done. Some only
    /// while the install is fresh ([`RESTART_PENDING_S`]), so a restart that
    /// never comes still fails.
    pub restart_pending: Option<String>,
    /// The gate's green target IS the served commit (AF-1099): nothing newer
    /// has passed CI, so the server already runs the newest green commit and
    /// any lag is CI's, not the builder's. `target_wait_s` is None both here
    /// and when the gate names no target, which is why this is its own field:
    /// 2026-10-31 12:16Z failed at 1811 s while a49570af4's CI was still
    /// running and e5d51cd68, the served commit, was the green target.
    pub target_is_served: bool,
    /// The activation gate's own verdict and target, as read, for the
    /// evidence (AF-1121): a failure at 22:35Z on 2026-10-31 recorded only
    /// gate_hold=null and target_wait_s=null, which cannot tell a missing
    /// target from a green one the builder held under SHELL-RUN DEFER (the
    /// builder log showed the latter). None when the gate file is unreadable.
    pub gate_verdict: Option<String>,
    pub gate_target: Option<String>,
}

/// How long an installed-but-not-yet-served build is treated as a restart in
/// progress rather than a stall.
pub const RESTART_PENDING_S: i64 = 300;

/// The gate's own words for a hold, from `activation-gate.json`. Pure so the
/// mapping is tested; the caller reads the file.
/// Seconds the gate's green target has waited for the builder: `now` minus the
/// gate file's `target_since`, when the target is set and is not `served`.
/// Pure so the comparison is tested; the caller passes the clock.
pub fn target_wait_s(gate: &serde_json::Value, served: &str, now: i64) -> Option<i64> {
    let target = gate["target"].as_str().unwrap_or("");
    let n = target.len().min(served.len());
    if target.is_empty() || (n >= 7 && target[..n] == served[..n]) {
        return None;
    }
    let since = gate["target_since"].as_i64()?;
    Some((now - since).max(0))
}

pub fn gate_hold_reason(gate: &serde_json::Value, served: &str) -> Option<String> {
    let tip = gate["tip"].as_str().unwrap_or("");
    let state = gate["tip_state"].as_str().unwrap_or("unknown");
    // Same commit when one id is a prefix of the other (served is often short).
    let same = |a: &str, b: &str| {
        let n = a.len().min(b.len());
        n >= 7 && a[..n] == b[..n]
    };
    match gate["verdict"].as_str() {
        Some("ci_gate_no_green") => {
            let held = gate["held"].as_i64().map(|n| format!(" in the last {n}")).unwrap_or_default();
            Some(format!(
                "the CI gate is holding: no main commit{held} passed CI, and main's tip {} is {state}",
                short(tip)
            ))
        }
        // AMUX-6540: the gate's two other hold verdicts. 477 failures in a day
        // read "the builder may be ticking and still shipping nothing" while the
        // gate file said ci_gate_held_back: the server was ALREADY on the newest
        // green commit and the commits after it had not passed CI. That is CI's
        // to fix, as much as no_green is. held_back counts only when the served
        // commit IS the gate's target: a target the builder has not shipped is
        // still the builder's.
        Some("ci_gate_held_back") if same(gate["target"].as_str().unwrap_or(""), served) => {
            let n = gate["held"].as_i64().unwrap_or(0);
            Some(format!(
                "the CI gate is holding: the server already runs the newest green commit {}, and \
                 the {n} newer commit(s) up to main's tip {} are {state}",
                short(served),
                short(tip)
            ))
        }
        Some("ci_gate_no_rollback") => Some(format!(
            "the CI gate is holding: the newest green commit is older than the live build, so it \
             keeps the live build rather than roll back; main's tip {} is {state}",
            short(tip)
        )),
        _ => None,
    }
}

/// When did origin/main first move PAST `served`?
///
/// Takes `git log -g --format='%H %gd' --date=unix origin/main` output
/// (newest first) and returns the reflog timestamp of the entry immediately
/// NEWER than the one matching `served`. That is the moment the current
/// divergence began, which is the quantity `deploy.served_commit_is_current`
/// is named for.
///
/// Pure so the walk can be tested: the bug this replaces (AMUX-4977) was in
/// the arithmetic, not in the shelling out, and it was invisible because it
/// lived inside an async git call.
///
/// None means the served commit is not in the window — a fresh clone, a pruned
/// reflog, or a build that never came from origin/main. The caller must fall
/// back and SAY that it did.
pub fn divergence_began_at(reflog: &str, served: &str) -> Option<i64> {
    if served.is_empty() {
        return None;
    }
    let ts_of = |gd: &str| -> Option<i64> {
        gd.rsplit_once('{')?
            .1
            .trim_end_matches('}')
            .parse::<i64>()
            .ok()
    };
    let mut newer_ts: Option<i64> = None;
    // Bounded: this runs on every tick and a reflog can be long.
    for line in reflog.lines().take(200) {
        let mut it = line.split_whitespace();
        let (Some(sha), Some(gd)) = (it.next(), it.next()) else {
            continue;
        };
        if sha.starts_with(served) || served.starts_with(sha) {
            return newer_ts;
        }
        newer_ts = ts_of(gd);
    }
    None
}

/// Default patience before a lag is a stall. A release build on this hardware
/// was measured at 26m48s (CLAUDE.md), so the builder needs room to notice and
/// finish one. Env-tunable because that is one box's number.
pub fn deploy_lag_threshold_s() -> i64 {
    std::env::var("AMUX_DEPLOY_LAG_WARN_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1_800)
}

/// How long a red main may hold deploys before the hold itself fails the
/// check (AF-1582). Shorter holds pass as CI in progress.
pub fn deploy_red_hold_threshold_s() -> i64 {
    std::env::var("AMUX_DEPLOY_RED_HOLD_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(3_600)
}

/// GitHub #548: is the process that starts every worker (the tmux server) on
/// macOS's Developer Tools list? Without it Gatekeeper scans each fresh test
/// binary on its first run and shows a "Verifying" panel over the owner's work.
/// `rows` is TCC's own (client, auth_value) list for that permission; `Err` is
/// why it or the launcher could not be read, which is unknown, never a pass.
pub fn worker_launcher_is_developer_tool(read: Result<(String, Vec<(String, i64)>), String>) -> Vec<InvariantResult> {
    const ID: &str = "host.worker_launcher_is_developer_tool";
    let (launcher, rows) = match read {
        Ok(r) => r,
        Err(why) => return vec![InvariantResult::unknown(ID, why)],
    };
    let allowed = rows.iter().any(|(c, auth)| *c == launcher && *auth == 2);
    let evidence = json!({"launcher": launcher, "measured": true, "n_considered": rows.len()});
    if allowed {
        return vec![InvariantResult::pass(ID).evidence(evidence)];
    }
    vec![InvariantResult::fail(
        ID,
        format!("{launcher} is allowed under Developer Tools, so macOS does not scan each new test binary"),
        format!("{launcher} is not allowed there, so builds show \"Verifying\" panels. To stop them: System Settings > \
            Privacy & Security > Developer Tools, press +, press Cmd-Shift-G, paste {launcher}, add it and turn it on. \
            An upgrade of tmux changes this path and needs it added again."),
    )
    .evidence(evidence)]
}

/// Does every version row that says its content is kept still have its blob?
/// (docs/design/universal-versioning.md, recovery.) A row whose blob is gone
/// lists in History and then fails to restore: the loss is silent until the
/// day someone needs that version. `read` is `(blobs checked, stored blobs,
/// missing (id, asset, sha))`; `Err` is why the store could not be read,
/// which is unknown, never a pass. Saving the same bytes again heals a row
/// (`version_blob_healed`).
pub fn versions_rows_have_blobs(read: Result<crate::api::versions::MissingBlobs, String>) -> Vec<InvariantResult> {
    const ID: &str = "versions.rows_have_blobs";
    let (checked, total, missing) = match read {
        Ok(r) => r,
        Err(why) => return vec![InvariantResult::unknown(ID, why)],
    };
    let evidence = json!({
        "measured": true, "n_considered": checked, "stored_blobs": total,
        "capped": checked < total, "missing": missing.len(),
        "examples": missing.iter().take(10).map(|(id, asset, sha)| json!({"id": id, "asset": asset, "sha256": sha})).collect::<Vec<_>>(),
    });
    if missing.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(evidence)];
    }
    vec![InvariantResult::fail(
        ID,
        "every stored version's blob is on disk under ~/.amux/objects",
        format!("{} of {checked} stored blobs are missing; those versions list in History and cannot be restored", missing.len()),
    )
    .evidence(evidence)
    .magnitude(missing.len() as i64)]
}

/// DOES THE SERVED COMMIT ADVANCE WHEN origin/main MOVES? (AMUX-4957)
///
/// The check that would have caught AMUX-4947 on day one and did not exist.
/// Through that wedge `deploy.builder_is_ticking` PASSED continuously: it takes
/// one input, the builder log's age, and the builder was emitting 92
/// `cargo_build_backoff` lines at ~60s intervals. Meanwhile /health's commit sat
/// frozen at 2c375773 while origin/main was four commits ahead, with 177 BUILD
/// FAILED lines in the same log. Days of fleet-wide deploy outage under a green
/// tick on the one check whose stated purpose was to catch it.
///
/// NOT A WIDENED `builder_is_ticking`. Log age and deploy progress are
/// different questions with different healthy states: a builder can be
/// legitimately quiet mid-build, and legitimately busy while shipping nothing.
/// One name with two failure modes would tell a reader neither.
///
/// A COMMIT MID-BUILD IS NORMAL and must not fire, which is why the predicate
/// is the age of the OLDEST unserved commit rather than the mere existence of
/// one. An unreadable origin or an unavailable served commit is UNKNOWN, never
/// pass: an unmeasured probe is not health.
pub fn served_commit_is_current(
    lag: Option<&DeployLag>,
    why_unmeasured: &str,
    threshold_s: i64,
) -> Vec<InvariantResult> {
    const ID: &str = "deploy.served_commit_is_current";
    let Some(lag) = lag else {
        return vec![InvariantResult::unknown(ID, why_unmeasured.to_string())];
    };
    if lag.behind <= 0 {
        return vec![InvariantResult::pass(ID).evidence(json!({
            "served": lag.served, "origin_head": lag.origin_head,
            "behind": 0, "measured": true, "age_source": lag.age_source,
        }))];
    }
    let evidence = json!({
        "served": lag.served,
        "origin_head": lag.origin_head,
        "behind": lag.behind,
        "oldest_unserved_age_s": lag.oldest_unserved_age_s,
        "threshold_s": threshold_s,
        "measured": true,
        "age_source": lag.age_source,
        "gate_hold": lag.gate_hold,
        "restart_pending": lag.restart_pending,
        "target_is_served": lag.target_is_served,
        "gate_verdict": lag.gate_verdict,
        "gate_target": lag.gate_target,
        "target_wait_s": lag.target_wait_s,
        "red_hold_threshold_s": deploy_red_hold_threshold_s(),
    });
    // The builder's own clock (AF-1055): with a green target named, judge it by
    // how long THAT has waited, not by how long main has been ahead.
    let builder_late = match lag.target_wait_s {
        Some(w) => w > threshold_s,
        None => !lag.target_is_served,
    };
    // A red main that has held deploys this long fails on its own (AF-1582):
    // 2026-12-03 main's rust stayed red 7.7 h and the server sat on one commit
    // for 9 h, while this passed because the served commit was the newest
    // green one and the CI watcher that was meant to report it was paused.
    let red_hold_s = deploy_red_hold_threshold_s();
    let red_held_long = lag.gate_hold.is_some() && lag.oldest_unserved_age_s > red_hold_s;
    if !red_held_long
        && (lag.oldest_unserved_age_s <= threshold_s || lag.restart_pending.is_some() || !builder_late)
    {
        // Behind, but not yet longer than a build plausibly takes.
        return vec![InvariantResult::pass(ID).evidence(evidence)];
    }
    let why = match (&lag.gate_hold, lag.target_wait_s) {
        (Some(hold), _) => format!(
            "The builder is not the fault: {hold}, past the {red_hold_s}s a red main may hold \
             deploys (AMUX_DEPLOY_RED_HOLD_S). Fix main's CI: the newest failed run on main names \
             the test; scripts/main-ci-watch.sh carries it to a card only while its schedule is \
             enabled. The server follows once a commit is green."
        ),
        (None, Some(w)) => format!(
            "The builder has had a green commit to ship for {w}s and has not; check \
             `cargo_build_backoff`, SHELL-RUN DEFER and BUILD FAILED in the builder log \
             (AMUX-4947/AMUX-4957)."
        ),
        (None, None) => "The builder may be ticking and still shipping nothing; check \
                 `cargo_build_backoff` and BUILD FAILED in the builder log (AMUX-4947/AMUX-4957)."
            .to_string(),
    };
    vec![InvariantResult::fail(
        ID,
        "the served commit advances when origin/main moves".to_string(),
        format!(
            "serving {} while origin/main is {} — {} commit(s) behind, and the oldest unserved \
             commit has been waiting {}s (over the {}s a build is given). {why}",
            short(&lag.served),
            short(&lag.origin_head),
            lag.behind,
            lag.oldest_unserved_age_s,
            threshold_s,
        ),
    )
    .evidence(evidence)]
}

fn short(sha: &str) -> String {
    sha.chars().take(12).collect()
}

pub fn builder_has_ticked_recently(
    log_age_s: Option<f64>,
    interval_s: f64,
    max_intervals: f64,
) -> Vec<InvariantResult> {
    const ID: &str = "deploy.builder_is_ticking";
    let Some(age) = log_age_s else {
        return vec![InvariantResult::unknown(
            ID,
            "builder log could not be stat'd, so its age is unobserved",
        )
        .entity("server-rs-builder")];
    };
    if !age.is_finite() || age < 0.0 || !interval_s.is_finite() || interval_s <= 0.0 {
        return vec![InvariantResult::unknown(
            ID,
            format!("unusable inputs: age={age:?}s interval={interval_s:?}s"),
        )
        .entity("server-rs-builder")];
    }
    let budget = interval_s * max_intervals;
    if age <= budget {
        vec![InvariantResult::pass(ID).entity("server-rs-builder")]
    } else {
        vec![InvariantResult::fail(
            ID,
            format!("builder log written within {budget:.0}s ({max_intervals:.0} x {interval_s:.0}s interval)"),
            // SAY ONLY WHAT LOG AGE ESTABLISHES (AMUX-4923). This used to
            // close with "deploys stop silently and /health commit stops
            // moving", which this function has no input to observe: its only
            // argument is `log_age_s`. The claim is not merely unproven, it is
            // separable from the measurement in BOTH directions, and the false
            // direction is the expensive one.
            //
            // Measured this session: through the AMUX-4947 deploy wedge the
            // builder emitted 92 `cargo_build_backoff` lines at ~60s intervals,
            // so its log was never stale and this check PASSED, while /health
            // stayed frozen at 2c375773 and origin/main moved four commits
            // ahead. A total deploy outage, for days, underneath a green tick.
            //
            // A stale log is still worth catching and this still catches it.
            // What it must not do is let a reader take the pass as evidence
            // that deploys are landing, which is what the old sentence invited.
            format!(
                "last write {age:.0}s ago, about {missed:.0} missed cycle(s). This measures the \
                 builder LOG only: a builder that keeps logging while every build fails passes \
                 this check, so a pass is not evidence that deploys are landing (AMUX-4923)",
                missed = age / interval_s
            ),
        )
        .entity("server-rs-builder")]
    }
}

pub fn conversations_are_not_shared(pairs: &[(String, String)]) -> Vec<InvariantResult> {
    const ID: &str = "conversation.one_lane_each";
    let mut by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (session, conv) in pairs {
        if conv.trim().is_empty() {
            continue; // a lane with no conversation yet cannot collide
        }
        by.entry(conv.as_str()).or_default().push(session.as_str());
    }
    let mut out = Vec::new();
    for (conv, mut lanes) in by {
        lanes.sort();
        let short: String = conv.chars().take(8).collect();
        if lanes.len() == 1 {
            out.push(InvariantResult::pass(ID).entity(&short));
        } else {
            out.push(
                InvariantResult::fail(
                    ID,
                    format!("conversation {short} is held by exactly 1 lane"),
                    format!("held by {}: {}", lanes.len(), lanes.join(", ")),
                )
                .entity(&short),
            );
        }
    }
    out
}

/// A card's reviewer must not be the lane that owns it (AMUX-2563).
///
/// The card asked for the SOPHISTICATED version of this — stamp assignments
/// with a conversation id and refuse a review authored from the same transcript
/// — on the theory that two differently-named lanes could share one
/// conversation. Measured 2026-08-11: 99 conversation ids in use, ZERO shared,
/// so that hazard has no live instances (`conversations_are_not_shared` above
/// is what keeps it that way).
///
/// The COARSE version does: 4 live cards carry `reviewer == session`. A lane
/// listed as its own reviewer is self-review by name alone, and no conversation
/// id is needed to see it. Building the fine-grained guard while this went
/// unchecked would have been a guard on the case that does not happen, next to
/// an open door on the case that does.
///
/// Reports rather than refuses: existing assignments belong to whoever made
/// them (ethos rule 8), and a check that surfaces four cards is what lets a
/// human decide, where a retroactive sweep would decide for them.
pub fn reviewer_is_independent(cards: &[(String, String, String)]) -> Vec<InvariantResult> {
    const ID: &str = "board.reviewer_is_independent";
    let mut out = Vec::new();
    for (id, session, reviewer) in cards {
        let (s, r) = (session.trim(), reviewer.trim());
        if r.is_empty() {
            continue; // no reviewer assigned — nothing to be independent of
        }
        if s.is_empty() {
            continue; // unowned card; independence is undefined, not violated
        }
        if s.eq_ignore_ascii_case(r) {
            out.push(
                InvariantResult::fail(
                    ID,
                    format!("{id}: reviewer differs from the owning lane"),
                    format!("both are {s} — the lane would be reviewing its own work"),
                )
                .entity(id),
            );
        } else {
            out.push(InvariantResult::pass(ID).entity(id));
        }
    }
    out
}

/// WHICH UNIT IS EACH `ts` COLUMN IN? (AF-184)
///
/// Five tables in this schema carry a column literally named `ts` and they use
/// TWO different units, with nothing in the name to say which:
///
/// ```text
/// SECONDS       _amux_request_log.ts, session_events.ts, token_ledger.ts
/// MILLISECONDS  cmd_history.ts, _amux_ledger.ts (and interaction_log.ts, dropped 2026-11-26)
/// ```
///
/// This has now cost four separate sessions. Two on one evening wrote
/// `datetime(ts,'unixepoch')` against `interaction_log` and compared to a
/// seconds cutoff, so the filter was ~1000x too small and matched the entire
/// table — one of them nearly reported the whole historical backlog as post-fix
/// regressions (recorded in ethos rule 7). On 2026-08-23 amux read
/// `_amux_request_log.ts` as milliseconds from the other direction and got
/// "496040 hours ago", and was one absurd value away from filing two cards
/// against already-fixed bugs.
///
/// The tell that saved that one was the VALUE, not a review. That is the whole
/// argument for checking it here: a unit error is invisible in the code and
/// glaring in the data, so the check belongs where the data is.
///
/// This table is the DECLARATION. A column absent from it is a failure, not a
/// pass — adding a timestamp column should force its author to say which unit it
/// is, which is the only durable fix short of renaming every column.
///
/// SCOPE, STATED BECAUSE AN UNSTATED EXEMPTION IS THE RULE-1 TRAP. amux caught
/// this in review: the first draft keyed on columns literally named `ts`, which
/// saw 15 of the 44 numeric timestamp columns in this schema and silently
/// exempted the other 29 — including `cmd_history.queued_at` and
/// `cmd_history.delivered_at`, two of the five MILLISECOND columns that are the
/// entire point of the check. A reader trusting the table would have assumed it
/// was exhaustive over timestamps rather than over one spelling of them.
///
/// So the filter is now: a column named `ts`, `*_ts`, `*_at`, `time` or
/// `timestamp`, whose DECLARED TYPE is numeric. Text columns are out of scope on
/// purpose — an ISO-8601 string says its own unit, which is exactly the property
/// the numeric ones lack. Declared type rather than a sampled value, so an empty
/// table is still in scope.
pub const TIMESTAMP_COLUMNS: &[(&str, &str, bool)] = &[
    // (table, column, is_millis) — MEASURED against the live database, not read
    // off the migrations. 44 numeric timestamp columns; 5 are milliseconds and
    // they are the whole trap.
    ("_amux_invariant_incident", "resolved_at", false),
    // 20261226064957: one row per person (api/people.rs), epoch seconds.
    ("people", "created_at", false),
    ("person_identities", "created_at", false),
    ("person_identities", "last_at", false),
    // 20261224193000: Scheduling (api/bookings/), epoch seconds.
    ("bk_types", "updated_at", false),
    ("bk_schedules", "updated_at", false),
    ("bk_bookings", "starts", false),
    ("bk_bookings", "ends", false),
    ("bk_bookings", "updated_at", false),
    ("bk_links", "created_at", false),
    ("bk_polls", "updated_at", false),
    // 20261226013000: artifacts, grants and access tokens (api/access.rs now()), epoch seconds.
    ("_amux_artifacts", "created_at", false),
    ("_amux_artifacts", "deleted_at", false),
    ("_amux_artifact_grants", "created_at", false),
    ("_amux_artifact_grants", "revoked_at", false),
    ("_amux_access_tokens", "created_at", false),
    // 20261226203000: what came from what (api/lineage.rs), epoch seconds.
    ("_amux_lineage", "at", false),
    // 20261226213000: features (api/features.rs), epoch seconds.
    ("_amux_features", "changed_at", false),
    ("_amux_feature_versions", "changed_at", false),
    // 20261226200000: worker definitions (api/definitions.rs, access::now()), epoch seconds.
    ("_amux_definition_versions", "created_at", false),
    ("_amux_definition_versions", "moved_at", false),
    ("_amux_definition_users", "agreed_at", false),
    ("_amux_definition_learned", "created_at", false),
    ("_amux_definition_runs", "started_at", false),
    ("_amux_definition_marks", "created_at", false),
    // 20261225170000: App repositories and releases (api/app_release.rs now()), epoch seconds.
    ("app_repos", "linked_at", false),
    ("app_release_workers", "allowed_at", false),
    ("app_releases", "created_at", false),
    ("app_lands", "created_at", false),
    ("app_lands", "finished_at", false),
    ("app_releases", "finished_at", false),
    // 20261225172643: reviews (api/reviews.rs now()), epoch seconds.
    ("review_changes", "created_at", false),
    ("review_versions", "version_at", false),
    ("reviews", "requested_at", false),
    ("reviews", "first_response_at", false),
    ("reviews", "decided_at", false),
    ("review_events", "at", false),
    ("review_imports", "read_at", false),
    // 20261225180000: background operations (api/ops.rs now_ms()), milliseconds.
    ("_amux_ops", "next_attempt_at", true),
    ("_amux_ops", "created_at", true),
    ("_amux_ops", "updated_at", true),
    ("_amux_ops", "finished_at", true),
    // 20261224180000: signatures (api/signatures/store.rs now()), epoch seconds.
    ("sig_docs", "updated_at", false),
    ("sig_codes", "at", false),
    ("sig_sessions", "expires", false),
    ("sig_mail", "next_at", false),
    ("sig_mail", "at", false),
    ("sig_templates", "updated_at", false),
    // 20261224110021: document edits (api/doc_edits.rs), epoch seconds.
    ("doc_edits", "started_at", false),
    ("doc_edits", "ts", false),
    ("doc_authorship", "ts", false),
    // 0204: one row per signed-in device (api/owner_sessions.rs), epoch seconds.
    ("owner_sessions", "created_at", false),
    ("owner_sessions", "expires_at", false),
    ("owner_sessions", "revoked_at", false),
    // 0169: the CRM (api/crm.rs, api/crm_accounts.rs) writes epoch seconds.
    ("crm_contacts", "icp_scored_at", false),
    // 0190: the owner approved a person's own copy (api/crm_outbound.rs approve_copy), epoch seconds.
    ("crm_enrollments", "copy_approved_at", false),
    ("crm_contacts", "unsubscribed_at", false),
    ("crm_contacts", "bounced_at", false),
    ("crm_accounts", "icp_scored_at", false),
    ("crm_lookalikes", "found_at", false),
    ("crm_deal_stages", "at", false),
    ("crm_touches", "accepted_at", false),
    // 0186: the CRM sender (runtime_jobs/crm_sender.rs) writes epoch seconds.
    ("crm_mailboxes", "dns_checked_at", false),
    ("crm_warmup", "sent_at", false),
    ("crm_warmup", "checked_at", false),
    ("crm_warmup", "replied_at", false),
    // 20261226100000 and 20261226100500: values with history, and who wrote to whom; epoch seconds.
    ("crm_values", "active_until", false),
    ("crm_correspondents", "wrote_at", false),
    ("crm_correspondents", "heard_at", false),
    // 0170: api/crm_agent.rs writes epoch seconds.
    ("crm_channels", "last_checked_at", false),
    ("crm_channels", "last_changed_at", false),
    ("crm_touches", "approved_at", false),
    ("crm_touches", "done_at", false),
    ("crm_touches", "due_announced_at", false),
    // 0198 (AMUX-557): api/crm_seq_approval.rs writes now_secs(), epoch seconds.
    ("crm_sequences", "approved_at", false),
    ("crm_sequences", "paused_at", false),
    ("crm_touches", "window_opened_at", false),
    // 0175: api/outbound.rs writes now_f64() as i64, epoch seconds.
    // 20261223205731: the decision record (api/decision_record.rs), epoch seconds.
    ("turn_captures", "started_at", false),
    ("turn_captures", "ended_at", false),
    ("turn_captures", "world_at", false),
    ("turn_captures", "end_world_at", false),
    ("decision_records", "proposed_at", false),
    ("decision_records", "decided_at", false),
    ("outbound_requests", "created_at", false),
    ("outbound_requests", "decided_at", false),
    ("outbound_requests", "window_until", false),
    ("outbound_requests", "done_at", false),
    // 0194: the scheduled send time and the next retry, epoch seconds.
    ("outbound_requests", "send_at", false),
    ("outbound_requests", "next_try_at", false),
    // api/history.rs (pin_message) writes epoch milliseconds.
    ("message_pins", "pinned_at", true),
    // api/palette_history.rs writes Date-style epoch milliseconds (now_ms).
    ("nav_visits", "last_at", true),
    ("nav_picks", "last_at", true),
    // 0158: api/calls.rs writes now_f64() epoch seconds.
    ("calls", "requested_at", false),
    ("calls", "approved_at", false),
    ("calls", "started_at", false),
    ("calls", "ended_at", false),
    // 0155: runtime_jobs/goal_check.rs writes the check's epoch seconds.
    ("goal_samples", "at", false),
    // 0161: api/approval_cards.rs writes config::now_f64() epoch seconds.
    ("_amux_approval_cards", "filed_at", false),
    ("_amux_approval_cards", "expires_at", false),
    ("_amux_approval_cards", "decided_at", false),
    // 0160: api/ledger_checkpoint.rs writes epoch milliseconds (now_ms).
    ("_amux_ledger_checkpoints", "ts", true),
    ("_amux_ledger_checkpoint_exports", "ts", true),
    // 0162: api/schedule_authority.rs writes chrono::Utc::now().timestamp() epoch seconds.
    ("worker_sponsors", "set_at", false),
    ("org_members", "offboarded_at", false),
    // 0157: api/ledger.rs writes epoch milliseconds (the command's own ts;
    // prune stamps Utc::now().timestamp_millis()).
    ("_amux_ledger", "ts", true),
    ("_amux_ledger_anchor", "pruned_at", true),
    // 0164: api/mfa.rs, api/sso.rs and api/scim.rs write chrono::Utc::now().timestamp() epoch seconds.
    ("org_invites", "mfa_at", false),
    ("org_invites", "seen_at", false),
    ("mfa_factors", "created_at", false),
    ("mfa_factors", "confirmed_at", false),
    ("mfa_factors", "locked_until", false),
    ("mfa_recovery_codes", "created_at", false),
    ("mfa_recovery_codes", "used_at", false),
    ("scim_tokens", "created_at", false),
    ("scim_tokens", "last_used_at", false),
    ("scim_tokens", "revoked_at", false),
    // 0163: api/governance.rs writes epoch milliseconds (now_ms).
    ("_amux_ledger", "redacted_at", true),
    ("_amux_ledger_holds", "placed_at", true),
    ("_amux_ledger_holds", "lifted_at", true),
    ("_amux_ledger_holds", "from_ts", true),
    ("_amux_ledger_holds", "to_ts", true),
    ("_amux_ledger_erasures", "at", true),
    // 0156: api/directive.rs writes now_f64() epoch seconds.
    ("directives", "issued_at", false),
    ("directives", "delivered_at", false),
    ("directives", "resent_at", false),
    ("directives", "told_at", false),
    ("directives", "acked_at", false),
    // 0152: api/decision_digest.rs writes now_f64() epoch seconds.
    ("decision_digest_recommendations", "set_at", false),
    ("decision_digest_ledger", "updated_at", false),
    // Messages (0137): api/conversations.rs writes epoch milliseconds.
    ("conversation_posts", "edited_at", true),
    ("conversation_posts", "deleted_at", true),
    ("conversation_pins", "pinned_at", true), // 0144: conversations.rs pin_post writes now_ms()
    ("profiles", "updated_at", true),
    // Channel settings (0139): conversations.rs writes the channel columns
    // with Utc::now().timestamp() and membership rows with now_ms().
    ("conversation_members", "ts", true),
    // 0210 and 0211: api/conversations/reminders.rs and collab.rs write now_ms().
    ("conversation_reminders", "due_at", true),
    ("conversation_reminders", "created_at", true),
    ("conversation_reminders", "fired_at", true),
    ("conversation_prefs", "updated_at", true),
    ("conversation_saved", "remind_at", true),
    ("conversation_saved", "reminded_at", true),
    ("conversation_saved", "created_at", true),
    ("conversation_drafts", "updated_at", true),
    ("conversation_scheduled", "send_at", true),
    ("conversation_scheduled", "created_at", true),
    ("conversation_status", "updated_at", true),
    ("conversation_status", "until", true),
    ("conversation_status", "dnd_until", true),
    ("conversation_usergroups", "updated_at", true),
    ("conversation_reaction_log", "ts", true),
    ("group_config", "channel_created_at", false),
    ("group_config", "channel_archived_at", false),
    ("link_previews", "fetched_at", true),
    // The chat bridge (0136): bridge/mod.rs writes epoch milliseconds.
    ("bridge_links", "linked_at", true),
    ("bridge_inbound", "received_at", true),
    ("bridge_outbound", "created_at", true),
    ("bridge_outbound", "sent_at", true),
    // Social posts (0134): api/social.rs now() is chrono timestamp(), epoch seconds.
    ("social_posts", "posted_at", false),
    ("social_post_metrics", "fetched_at", false),
    // Account snapshots (0195): social_account.rs stores social::now(), epoch seconds.
    ("social_account_metrics", "taken_at", false),
    // The posting queue (0138): social_publish.rs uses the same social::now().
    ("social_queue", "scheduled_at", false),
    ("social_queue", "next_attempt_at", false),
    ("social_queue", "claimed_at", false),
    ("social_queue", "created_at", false),
    ("social_queue", "updated_at", false),
    // Posting slots (0192): social_slots.rs writes social::now(), epoch seconds.
    ("social_slots", "updated_at", false),
    // Map store (0128): map_store::now() is epoch seconds as f64.
    ("map_meta", "updated_at", false),
    ("map_pins", "created_at", false),
    ("map_pins", "updated_at", false),
    ("map_shares", "created_at", false),
    ("map_shares", "revoked_at", false),
    ("_amux_invariant_result", "ts", false),
    ("card_contracts", "deploy_at", false),
    ("land_queue", "done_at", false), // land_queue.rs: now_f64(); live 1791295108.5
    ("land_red", "opened_at", false), // land_red.rs: now_f64()
    ("land_red", "told_at", false),
    ("land_red", "updated_at", false),
    ("land_queue", "queued_at", false),
    ("schedules", "locked_at", false), // api/schedules.rs: Utc::now().timestamp()
    ("schedules", "pass_next_at", false), // runtime_jobs/schedule_check.rs: Utc::now().timestamp()
    ("schedules", "pass_checked_at", false), // runtime_jobs/schedule_check.rs: Utc::now().timestamp()
    ("land_queue", "started_at", false),
    ("card_contracts", "frozen_at", false), // measured: 1791242852.2 on 2026-10-06
    ("card_contracts", "review_at", false),
    ("card_contracts", "review_retry_at", false), // unix_now + retry seconds
    ("card_contracts", "review_capacity_refunded_at", false), // original review_at
    ("card_prereviews", "retry_at", false), // unix_now + retry seconds
    ("prod_change_notices", "raised_at", false), // prod_change.rs: now + NOTICE_LEAD_S, epoch seconds
    ("_amux_media_jobs", "created_at", false), // UNVERIFIED: no rows yet; seconds is the convention every sibling follows
    ("_amux_media_jobs", "updated_at", false), // UNVERIFIED: no rows yet; seconds is the convention every sibling follows
    // AMUX-3974's two tables. Both are EMPTY, so there is nothing to measure and
    // the convention argument above would be the only thing available. It is not
    // needed here: every write to these columns is derivable from source and all
    // five are `chrono::Utc::now().timestamp()`, which is SECONDS.
    //
    //   api/board.rs:6792         `let now = ...timestamp()`, feeding both the
    //                             insert at 6794 and update_state at 6850
    //   db/artifact_store.rs:90   takes that same `now` as its parameter
    //   api/verify.rs:145         `created_at: ...timestamp()`
    //
    // Zero occurrences of `timestamp_millis` in either store or in verify.rs. So
    // this is read off the writers rather than off the column names, which is
    // the distinction the guard exists to force.
    ("_amux_task_artifacts", "created_at", false),
    ("_amux_task_artifacts", "updated_at", false),
    ("_amux_verifications", "created_at", false),
    ("_amux_request_log", "ts", false),
    // Interaction writers use timestamp_millis(), matching browser Date.now().
    ("_amux_interactions", "created_at", true),
    ("_amux_interactions", "updated_at", true),
    // AF-175's boot column: which process wrote the row. Same unit as `ts` by
    // construction — it is `heartbeat::boot_at()`, the same clock — and the
    // one-sided restart predicate depends on `boot_at <= ts` holding, so a unit
    // mismatch here would not merely mislead a reader, it would silently
    // exclude or admit the wrong rows. Verified against 174 live rows: 0 with
    // boot_at > ts, and the magnitude is 1.78e9 (seconds), not 1.78e12.
    ("_amux_request_log", "boot_at", false),
    // _amux_task_artifacts.{created_at,updated_at} and
    // _amux_verifications.created_at (AMUX-3947, migrations 0044/0046; filed
    // as AMUX-81/AMUX-72/AMUX-73/AMUX-74 — the migrations and this
    // declaration landed in different commits) are declared just above,
    // right after the "AMUX-3974's two tables" comment -- a merge brought in
    // two independent additions of the same three columns, caught by this
    // test's own duplicate check (caught by CI on this merge, 2026-09-02).
    // Consolidated to the one
    // declaration; the file:line writer citations there are the fuller of
    // the two explanations.
    // AF-319's nudge feedback state. SECONDS: written from `now_f64()` in
    // `drive_lane`, the same clock every other board_drive timestamp uses.
    // Declared the hour it shipped, because this invariant caught it — the
    // migration landed at 04:1x and the check was red by the next sweep, which
    // is the check doing exactly what it exists for.
    ("board_drive_nudge_state", "last_nudge_at", false),
    // SECONDS: the per-card delivery budget is written from the same `now_f64()`
    // sample used by board-drive. `first_at` preserves the first delivery,
    // `last_at` receives `now`, and `next_at` receives `now + step` where the
    // step is expressed in seconds (migration 0082, reconciled by 0085).
    ("board_drive_nudge_budget", "first_at", false),
    ("board_drive_nudge_budget", "last_at", false),
    ("board_drive_nudge_budget", "next_at", false),
    // ATE-93 overlap coordination stamps every table from board.rs `now_secs()`
    // inside the same transaction as the board log/evidence writes. All seven
    // are therefore seconds; declaring them together keeps callback retries,
    // member sightings, resolution provenance, and merged refs comparable.
    ("board_overlap_callbacks", "updated_at", false),
    ("board_overlap_coordination", "created_at", false),
    ("board_overlap_coordination", "resolved_at", false),
    ("board_overlap_coordination", "updated_at", false),
    ("board_overlap_members", "created_at", false),
    ("board_overlap_members", "last_seen_at", false),
    ("board_overlap_refs", "created_at", false),
    // SECONDS: api/signals.rs `raise_in_store` stamps chrono::Utc::now().timestamp()
    // (migration 0088, AMUX-5237).
    ("board_signals", "raised_at", false),
    // SECONDS: api/signals.rs `create_subscription` and the fire path stamp
    // chrono::Utc::now().timestamp() (migration 0130).
    ("signal_fires", "fired_at", false),
    ("signal_subscriptions", "created_at", false),
    ("signal_subscriptions", "last_fired_at", false),
    // 0157: runtime_jobs/event_dispatch.rs writes epoch seconds.
    ("event_dispatch_cursor", "updated_at", false),
    // SECONDS: DEFAULT (unixepoch('subsec')) in migration 0061.
    ("board_change_log", "changed_at", false),
    ("chatgpt_oauth_requests", "decided_at", false), // chatgpt_app.rs, REAL epoch seconds
    ("chatgpt_oauth_tokens", "revoked_at", false), // chatgpt_app.rs, REAL epoch seconds
    ("bluetooth_samples", "received", false), // bluetooth.rs, epoch seconds
    ("bluetooth_samples", "ts", false),       // reading time, epoch seconds
    // 0202: Apple Health samples from the iPhone app (api/healthkit.rs), epoch seconds.
    ("health_samples", "start", false),
    ("health_samples", "end", false),
    ("health_samples", "received", false),
    ("health_deleted", "deleted", false),
    ("location_points", "received", false), // location.rs, epoch seconds
    ("location_points", "ts", false),       // phone fix time, epoch seconds
    ("location_visits", "arrival", false),
    ("location_visits", "departure", false),
    ("location_visits", "received", false),
    ("location_motion", "ts", false),
    ("location_motion", "received", false),
    ("location_place_names", "fetched_at", false), // location.rs area names, epoch seconds
    ("cmd_history", "delivered_at", true),
    ("cmd_history", "intake_called_at", false),
    ("cmd_history", "intake_retry_at", false),
    ("cmd_history", "queued_at", true),
    ("cmd_history", "ts", true),
    ("dictation_history", "ts", true),
    // 0197: api/dictation_events.rs writes epoch seconds (now_f64() as i64).
    ("dictation_events", "ts", false),
    ("guard_verdicts", "outcome_ts", false),
    ("guard_verdicts", "ts", false),
    // 28cdee7b added the table; `record` stamps chrono::Utc::now().timestamp(), which is seconds.
    ("host_metrics", "ts", false),
    // 0189: the clipboard history (runtime_jobs/clipboard.rs) writes epoch seconds.
    ("clipboard_history", "first_copied_at", false),
    ("clipboard_history", "last_copied_at", false),
    ("issue_files", "added_at", false),
    ("issue_tags", "added_at", false),
    // SECONDS, like every other `issues` timestamp. Set from `row.updated`,
    // which the caller stamps in seconds, and backfilled through
    // `strftime('%s', ...)` which yields seconds (AMUX-3609).
    ("issues", "closed_at", false),
    // SECONDS: the callback outbox stamps this from board.rs `now_secs()` in
    // the same write that updates the issue's seconds-valued `updated` field.
    ("issues", "callback_fired_at", false),
    // SECONDS, same as every other `issues` timestamp and for the same reason:
    // `entered_state_at_for_write` stamps `row.updated`, and `create_issue`
    // stamps the same `now` it writes to `created`/`updated`. Nothing backfilled
    // it, so there is no second unit to reconcile (AMUX-3947).
    //
    // Declared in the SAME COMMIT as the migration would have been better. It
    // was not, and the invariant filed AMUX-3952 four evaluations later: adding
    // a timestamp column is a two-part change and this file is the second part.
    ("issues", "entered_state_at", false),
    ("issues", "last_verified_at", false),
    // SECONDS, MEASURED on the live database 2026-09-14 (RR-0052 leases,
    // migration 0068): MAX(lease_heartbeat_at) 1789414128 and
    // MAX(lease_expires_at) 1789415928 against a `now` of 1789414183.
    ("issues", "lease_acquired_at", false),
    ("issues", "lease_expires_at", false),
    ("issues", "lease_heartbeat_at", false),
    ("layout_presets", "created_at", false),
    ("logs", "ts", false),
    ("file_opens", "opened_at", false), // epoch seconds, written by POST /api/fs/opened
    ("mdai_runs", "ts", false),
    ("org", "created_at", false),
    ("org_invites", "created_at", false),
    ("org_invites", "expires_at", false),
    ("org_invites", "used_at", false), // UNVERIFIED: no rows yet; seconds is the convention every sibling follows
    ("org_members", "joined_at", false), // UNVERIFIED: no rows yet; seconds is the convention every sibling follows
    // Both team writers use Utc::now().timestamp(); 0060 uses strftime('%s').
    ("org_teams", "created_at", false),
    ("owner_alerts", "ts", false),
    // AMUX-5270: every writer uses chrono Utc::now().timestamp().
    ("pinned_notes", "created_at", false), // UNVERIFIED: no rows yet; api/pinned.rs writes as_secs() and 0092 defaults to unixepoch()
    ("pinned_notes", "updated_at", false), // UNVERIFIED: no rows yet; same writer as created_at
    ("standing_approvals", "granted_at", false),
    ("standing_approvals", "expires_at", false),
    ("standing_approvals", "revoked_at", false),
    ("standing_approval_uses", "ts", false),
    // The Proxies tab is retired (MSG-95893); its table stays as the owner's data.
    ("proxies", "created_at", false),
    ("reclaim_quarantine", "created_at", false),
    // SECONDS, and MEASURED rather than assumed from the sibling convention:
    // `disk_watch::record_sample` passes an `f64` wall-clock and the one live
    // row reads 1787960274.53855 against a `now` of 1787961628 — seconds, with a
    // fractional part, not milliseconds (AMUX-3858).
    ("release_priority", "set_at", false), // api/pipelines_priority.rs: config::now_f64()
    ("release_priority_log", "at", false), // the same write
    ("regenerable_samples", "ts", false),
    ("reclaim_quarantine", "purged_at", false),
    ("reclaim_scans", "finished_at", false),
    ("reclaim_scans", "started_at", false),
    ("schedule_audit", "ts", false),
    ("schedule_runs", "ran_at", false),
    ("search_docs", "updated_at", false),
    ("send_dedup", "ts", false),
    ("server_downtime", "up_at", false),
    ("server_heartbeat", "beat_at", false),
    ("session_events", "ts", false),
    ("share_tokens", "created_at", false),
    ("share_tokens", "expires_at", false), // UNVERIFIED: no rows yet; seconds is the convention every sibling follows
    ("status_scope", "added_at", false),
    ("steering_history", "delivered_at", false),
    ("steering_history", "queued_at", false),
    ("steering_queue", "queued_at", false),
    ("steering_queue", "deliver_at", false),
    // SECONDS, MEASURED on the live database 2026-09-14 (RR-0052 attempts,
    // db/attempts.rs): MAX(started_at) 1789414003 and MAX(ended_at) 1789413676
    // against a `now` of 1789414183.
    ("task_attempts", "ended_at", false),
    ("task_attempts", "started_at", false),
    // Declared when 0176 moved these tables into migrations. SECONDS, MEASURED
    // on the live database 2026-11-26: task_episodes MAX(started_at) 1795727552,
    // card_budgets MAX(started_at) 1791495908.0, file_visits MAX(last_at)
    // 1795726148.6. _amux_brex_spend has no live rows yet; api/brex.rs writes
    // both columns with timestamp_millis(), so they are MILLISECONDS.
    ("task_episodes", "started_at", false),
    ("task_episodes", "start_captured_at", false),
    ("task_episodes", "ended_at", false),
    ("task_episodes", "end_captured_at", false),
    ("card_budgets", "started_at", false),
    ("card_budgets", "exhausted_at", false),
    ("file_visits", "last_at", false),
    ("_amux_brex_spend", "posted_at", true),
    ("_amux_brex_spend", "created_at", true),
    ("token_ledger", "ts", false),
    ("skill_usage", "ts", false), // transcript timestamps, stored as unix seconds (AMUX-5340)
    ("trace_archive", "archived_at", false), // measured 2026-09-27: 1790517771..1790535244 over 5405 rows
    ("waitlist", "ts", false), // UNVERIFIED: no rows yet; seconds is the convention every sibling follows
    ("conversation_posts", "ts", true), // conversations.rs writes now_ms(); 0117 says "unix millis"
];

/// Does each declared timestamp column actually hold what readers assume?
///
/// `observed` is `(table.column, MAX(value))` — `None` when the table is empty,
/// which is UNKNOWN and not a pass: an empty table is an absence of evidence and
/// reporting it as green is the silence-reads-as-health failure this repo has a
/// rule about.
///
/// `undeclared` is any timestamp-shaped column the schema has and
/// [`TIMESTAMP_COLUMNS`] does not. Those fail: an undeclared unit is exactly the
/// state that produced every incident above.
/// `sampled` is how many of the newest rows each `observed` value was taken
/// from, or 0 for the whole table. It exists so a `None` says what it actually
/// means: after AMUX-3836 the probe reads the newest rows rather than scanning
/// the table, and "empty" and "nothing in the newest N rows" are different
/// claims about the schema. Reporting the first when you measured the second is
/// the shape ethos rule 4 is about, and the caller is the only one that knows.
pub fn timestamp_units_are_what_readers_assume(
    observed: &[(String, Option<f64>)],
    undeclared: &[String],
    now: f64,
    sampled: usize,
) -> Vec<InvariantResult> {
    const ID: &str = "schema.timestamp_units_declared";
    // Generous: a year ahead for clock skew, ten years back for old rows. The
    // discriminator is 1000x, so the window does not need to be tight — and a
    // tight one would be a tuned parameter guarding a factor-of-1000 error.
    const AHEAD: f64 = 86_400.0 * 365.0;
    const BEHIND: f64 = 86_400.0 * 3_650.0;
    let mut out = Vec::new();
    for name in undeclared {
        out.push(
            InvariantResult::fail(
                ID,
                format!("{name}: unit declared in TIMESTAMP_COLUMNS"),
                "timestamp-shaped column with no declared unit — say whether it is seconds or \
                 milliseconds, because the column name cannot"
                    .to_string(),
            )
            .entity(name),
        );
    }
    for (name, max) in observed {
        let declared = TIMESTAMP_COLUMNS
            .iter()
            .find(|(t, c, _)| format!("{t}.{c}") == *name)
            .map(|(_, _, ms)| *ms);
        let Some(is_millis) = declared else { continue };
        let Some(v) = *max else {
            let why = if sampled > 0 {
                format!(
                    "{name} has no value in the newest {sampled} rows — nothing to check the unit \
                     against. This is a bounded probe, so it is not a claim that the table is empty"
                )
            } else {
                format!("{name} is empty — no rows to check the unit against")
            };
            out.push(InvariantResult::unknown(ID, why).entity(name));
            continue;
        };
        let as_declared = if is_millis { v / 1000.0 } else { v };
        if as_declared <= now + AHEAD && as_declared >= now - BEHIND {
            out.push(InvariantResult::pass(ID).entity(name));
            continue;
        }
        // NAME THE OTHER READING. "out of range" sends the reader to the clock;
        // "this is seconds, not milliseconds" sends them to the one line that is
        // wrong. The whole incident is that the two are indistinguishable
        // without doing this arithmetic.
        let other = if is_millis { v } else { v / 1000.0 };
        let other_fits = other <= now + AHEAD && other >= now - BEHIND;
        out.push(
            InvariantResult::fail(
                ID,
                format!(
                    "{name} holds {} (declared)",
                    if is_millis { "milliseconds" } else { "seconds" }
                ),
                format!(
                    "MAX = {v:.0}, which under the declared unit is {:.0} hours from now{}",
                    (now - as_declared) / 3600.0,
                    if other_fits {
                        format!(
                            " — it fits as {} instead. Either the declaration or the writer is wrong.",
                            if is_millis { "SECONDS" } else { "MILLISECONDS" }
                        )
                    } else {
                        String::new()
                    }
                ),
            )
            .entity(name),
        );
    }
    out
}

/// A request cannot arrive before the process that served it booted (AMUX-3647).
///
/// This is the assumption the latency detectors now rest on, and it was being
/// ASSERTED rather than checked. `spans_own_restart` used to subtract a latency
/// from `ts` and call the result an arrival, which is a moment before the
/// request existed; the fix compares `ts < boot_at` instead, and that comparison
/// is only correct because migrations run inside `Store::open`, `record_boot`
/// stamps the boot straight after, and the listener binds several hundred lines
/// later. Measured at the time: 0 of 97,019 rows violate it.
///
/// The whole point of the check is that the structural argument could stop being
/// true without anybody noticing. Socket activation, an inherited listener, a
/// `record_boot` moved after the bind: each would make `since_boot_s` go
/// negative and each would look like nothing at all. A failing row here is not
/// cosmetic, it means the exclusion branch this repo believes is unreachable has
/// started firing.
///
/// UNKNOWN when no row carries a `boot_at`, because "the invariant holds" and
/// "the column was never populated" are different facts and a pass would say the
/// wrong one. That is the AMUX-3575 rule: a check that cannot run says so.
pub fn request_arrival_follows_boot(
    rows_with_boot: i64,
    arrivals_before_boot: i64,
    window_h: f64,
) -> Vec<InvariantResult> {
    const ID: &str = "reqlog.arrival_follows_boot";
    if rows_with_boot == 0 {
        return vec![InvariantResult::unknown(
            ID,
            format!("no request_log row in the last {window_h:.0}h carries a boot_at"),
        )];
    }
    if arrivals_before_boot == 0 {
        return vec![InvariantResult::pass(ID)];
    }
    vec![InvariantResult::fail(
        ID,
        format!("0 of {rows_with_boot} rows with ts < boot_at"),
        format!(
            "{arrivals_before_boot} request(s) in the last {window_h:.0}h are stamped BEFORE the \
             boot of the process that served them. `ts` is the request START, so this cannot \
             happen while the listener binds after record_boot — something moved. The latency \
             detectors' restart exclusion (autofix::spans_own_restart) is now live rather than \
             structurally false, and /api/logs/stats will report negative since_boot_s. Recheck: \
             SELECT COUNT(*) FROM _amux_request_log WHERE boot_at IS NOT NULL AND ts < boot_at;"
        ),
    )]
}

/// A `.git/index.lock` that no process holds and that nobody is reporting
/// (AF-504).
///
/// Reported by mixpeek-frustrations: a stale lock stalled a shared checkout for
/// ~20 minutes while every lane routed around it and none said so. Each lane saw
/// its own `git add` fail, retried, gave up, and worked another way; the LOCK was
/// never anyone's card, so the fleet had no way to know a checkout was wedged.
/// AF-503 shipped the half that reaches the BLOCKED lane, which is the one who
/// can act. This is the fleet-visibility half.
///
/// `size` is the sharpest signal and it is free: git writes the new index INTO
/// the lock and renames, so a live writer's lock GROWS. Zero bytes with a static
/// mtime is the stale shape. It is reported beside the age either way, because a
/// large lock that is old is a slow writer and a zero-byte lock that is old is
/// abandoned, and those want opposite responses.
///
/// `holder` follows the guard's `_lock_holder` protocol exactly, and the reason
/// is the whole point of that function: a probe that could not RUN must never
/// answer "nobody holds it". Ten minutes were lost to `lsof <file> 2>/dev/null
/// || echo no holder` printing the reassuring branch on a box with no lsof. So
/// an unmeasured holder yields UNKNOWN here, never a pass — a green invariant
/// over an unrunnable probe is worse than no invariant.
pub fn git_index_lock_is_not_stale(
    lock_exists: bool,
    age_s: i64,
    size_bytes: u64,
    holder: LockHolder,
    stale_after_s: i64,
) -> Vec<InvariantResult> {
    const ID: &str = "git.index_lock_not_stale";
    if !lock_exists {
        return vec![InvariantResult::pass(ID)];
    }
    let shape = if size_bytes == 0 {
        "0 bytes and not growing, which is the STALE shape".to_string()
    } else {
        format!("{size_bytes} bytes, so a writer has been filling it")
    };
    match holder {
        // A probe that did not run is UNKNOWN. This arm exists so that a box
        // without lsof reports "I could not tell" rather than a clean pass, and
        // it is the arm the whole check is shaped around.
        LockHolder::Unmeasured(why) => vec![InvariantResult::unknown(
            ID,
            format!(
                "index.lock has existed {age_s}s ({shape}), and the holder probe did NOT run \
                 ({why}). This is UNKNOWN, not clear — do not remove the lock on the strength \
                 of this result."
            ),
        )],
        LockHolder::Held(who) => {
            let mut r = InvariantResult::pass(ID);
            r.observed = format!("held by a live writer ({who}), age {age_s}s");
            vec![r]
        }
        LockHolder::Unheld if age_s <= stale_after_s => {
            let mut r = InvariantResult::pass(ID);
            r.observed =
                format!("no holder, but only {age_s}s old ({shape}) — ordinary contention");
            vec![r]
        }
        LockHolder::Unheld => vec![InvariantResult::fail(
            ID,
            format!("no index.lock, or one younger than {stale_after_s}s, or one with a holder"),
            format!(
                "index.lock has existed {age_s}s with NO process holding it open ({shape}). \
                 Every lane's `git add`/`commit` on this checkout fails while it sits there, \
                 and each one sees only its own failure — the lock is nobody's card, which is \
                 why a 20-minute stall went unreported. Removing it is destructive on a shared \
                 checkout and is a human's call, not this monitor's: confirm the mtime is still \
                 not advancing, then remove it."
            ),
        )],
    }
}

/// The holder verdict, as three states rather than a bool.
///
/// A bool would collapse `Unheld` and `Unmeasured`, which is the exact defect
/// this check exists to avoid — they read identically and want opposite
/// responses.
#[derive(Debug, Clone, PartialEq)]
pub enum LockHolder {
    Held(String),
    Unheld,
    Unmeasured(String),
}

#[cfg(test)]
mod ui_stuck_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn a_stuck_control_fails_and_an_old_one_passes() {
        let mut rows = BTreeMap::new();
        rows.insert("composer_send_stuck".to_string(), (2u64, 1_000u64, "composer".to_string(), "id=x".to_string()));
        // Within the window: named in the failure.
        let r = controls_do_not_stick(Some(&rows), 1_500, 86_400);
        assert_eq!(r[0].status, Status::Fail, "{:?}", r[0]);
        assert!(r[0].observed.contains("composer_send_stuck x2"), "{:?}", r[0]);
        // Out of the window: clear.
        let r = controls_do_not_stick(Some(&rows), 1_000 + 86_401, 86_400);
        assert_eq!(r[0].status, Status::Pass);
        // Unreadable: unknown, never a pass.
        assert_eq!(controls_do_not_stick(None, 0, 86_400)[0].status, Status::Unknown);
    }
}

#[cfg(test)]
mod divergence_began_at_tests {
    use super::divergence_began_at;

    /// The REAL reflog from 2026-09-23, verbatim, and the case that produced
    /// the false outage. origin/main moved to 30dd20a2 at 1790164340
    /// (07:52:20); the builder started 15s later. The old code dated the lag
    /// from the oldest unserved commit's committer timestamp, 70 minutes
    /// earlier, and failed a 1800s threshold 36 seconds in.
    const REAL: &str = "\
9ec06bac5da993d137eca4da6094842d7de10d66 origin/main@{1790168914}
30dd20a2015bdc3d6f80486aeb18252007c8f351 origin/main@{1790164340}
841862a3d055d86063a2fa713a759e5ae99bc257 origin/main@{1790159562}
45e6dd64800d1a7e009ba06688a6cf8c68474f56 origin/main@{1790157759}";

    #[test]
    fn the_lag_is_dated_from_when_origin_main_moved_past_the_served_commit() {
        // Serving 841862a3: the divergence began when 30dd20a2 landed.
        assert_eq!(
            divergence_began_at(REAL, "841862a3d055d86063a2fa713a759e5ae99bc257"),
            Some(1790164340)
        );
    }

    #[test]
    fn a_short_sha_matches_the_full_one_either_way_round() {
        // /health reports 12 chars; the reflog carries 40.
        assert_eq!(divergence_began_at(REAL, "841862a3d055"), Some(1790164340));
    }

    #[test]
    fn serving_the_current_head_has_no_divergence_to_date() {
        // Newest entry, so there is no NEWER one: nothing has landed since.
        assert_eq!(
            divergence_began_at(REAL, "9ec06bac5da993d137eca4da6094842d7de10d66"),
            None
        );
    }

    #[test]
    fn a_served_commit_absent_from_the_reflog_is_none_so_the_caller_can_say_so() {
        // Fresh clone, pruned reflog, or a build not from origin/main. The
        // caller must fall back AND publish age_source, or the old bug returns
        // silently.
        assert_eq!(
            divergence_began_at(REAL, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            None
        );
        assert_eq!(divergence_began_at(REAL, ""), None);
        assert_eq!(divergence_began_at("", "841862a3d055"), None);
    }

    #[test]
    fn a_malformed_reflog_line_is_skipped_rather_than_aborting_the_walk() {
        let messy = "not-a-reflog-line\n\
30dd20a2015bdc3d6f80486aeb18252007c8f351 origin/main@{1790164340}\n\
841862a3d055d86063a2fa713a759e5ae99bc257 origin/main@{1790159562}";
        assert_eq!(divergence_began_at(messy, "841862a3d055"), Some(1790164340));
    }

    /// An older commit still dates from ARRIVAL, which is the whole point: a
    /// wedged builder must still be caught. Serving 45e6dd64 while three
    /// pushes have landed since dates the stall from the FIRST of them.
    #[test]
    fn a_genuinely_wedged_deploy_dates_from_the_first_unserved_arrival() {
        assert_eq!(divergence_began_at(REAL, "45e6dd64800d"), Some(1790159562));
    }
}

#[cfg(test)]
mod git_index_lock_tests {
    use super::*;

    fn one(exists: bool, age: i64, size: u64, holder: LockHolder) -> InvariantResult {
        let mut v = git_index_lock_is_not_stale(exists, age, size, holder, 900);
        assert_eq!(v.len(), 1);
        v.pop().unwrap()
    }

    #[test]
    fn no_lock_is_a_pass() {
        assert_eq!(one(false, 0, 0, LockHolder::Unheld).status, Status::Pass);
    }

    /// THE CELL THIS EXISTS FOR. A lock nobody holds, older than the window, is
    /// the 20-minute stall: every lane's git fails, each sees only its own
    /// failure, and nothing in the fleet says a checkout is wedged.
    #[test]
    fn an_old_lock_with_no_holder_fails_and_says_why_nobody_reported_it() {
        let r = one(true, 1200, 0, LockHolder::Unheld);
        assert_eq!(r.status, Status::Fail);
        assert!(r.observed.contains("NO process holding it open"), "{r:?}");
        assert!(
            r.observed.contains("nobody's card"),
            "the result does not say why a 20m stall went unreported: {r:?}"
        );
        assert!(
            r.observed.contains("STALE shape"),
            "the zero-byte signal is missing: {r:?}"
        );
    }

    /// THE ARM THE WHOLE CHECK IS SHAPED AROUND. A probe that could not RUN must
    /// never read as clear. `lsof <file> 2>/dev/null || echo no holder` printing
    /// the reassuring branch on a box without lsof cost ten minutes once; a
    /// green invariant over an unrunnable probe would cost more, because
    /// everyone reads it and nobody questions it.
    #[test]
    fn an_unmeasured_holder_is_unknown_and_never_a_pass() {
        let r = one(
            true,
            5000,
            0,
            LockHolder::Unmeasured("lsof not found".into()),
        );
        assert_eq!(
            r.status,
            Status::Unknown,
            "an unrunnable probe passed: {r:?}"
        );
        assert!(r.observed.contains("UNKNOWN, not clear"), "{r:?}");
        assert!(
            r.observed.contains("lsof not found"),
            "the reason is dropped: {r:?}"
        );
    }

    /// A live writer is a PASS, however old. Ageing out a held lock would tell
    /// people to delete a lock a peer is actively writing through, which is the
    /// destructive direction.
    #[test]
    fn a_held_lock_passes_no_matter_how_old() {
        let r = one(true, 99_999, 4096, LockHolder::Held("git 123 owner".into()));
        assert_eq!(r.status, Status::Pass);
        assert!(r.observed.contains("held by a live writer"), "{r:?}");
    }

    /// THE CONTROL that keeps this from being "any lock is a failure". Ordinary
    /// contention is a lock that exists for a second or two, which happens
    /// constantly on a checkout with fifty lanes.
    #[test]
    fn a_young_lock_with_no_holder_is_ordinary_contention() {
        let r = one(true, 3, 0, LockHolder::Unheld);
        assert_eq!(
            r.status,
            Status::Pass,
            "routine contention was reported as a fault: {r:?}"
        );
        assert!(r.observed.contains("ordinary contention"), "{r:?}");
    }

    /// SIZE AND AGE ARE REPORTED TOGETHER because they disagree in a way that
    /// matters: a large old lock is a slow writer, a zero-byte old lock is
    /// abandoned, and the two want opposite responses.
    #[test]
    fn a_growing_lock_is_described_differently_from_an_empty_one() {
        let empty = one(true, 1200, 0, LockHolder::Unheld);
        let filled = one(true, 1200, 8192, LockHolder::Unheld);
        assert!(empty.observed.contains("STALE shape"), "{empty:?}");
        assert!(filled.observed.contains("8192 bytes"), "{filled:?}");
        assert!(
            filled.observed.contains("a writer has been filling it"),
            "a non-empty lock reads the same as an empty one: {filled:?}"
        );
    }
}

pub fn config_env_reaches_process(
    env_file: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Vec<InvariantResult> {
    const ID: &str = "config.env_reaches_process";
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for line in env_file.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() || !seen.insert(k.to_string()) {
            continue;
        }
        // Quotes are stripped because a value read straight out of the file
        // with its quotes attached is its own documented incident in this repo
        // (an `[ -d ]` test reported an existing directory as missing).
        let want = v.trim().trim_matches('"').trim_matches('\'');
        match lookup(k) {
            Some(got) if got == want => out.push(InvariantResult::pass(ID).entity(k)),
            // TWO STATES BEHIND ONE SYMPTOM, with opposite remedies (AMUX-3612).
            // Drift alone used to be the whole message, so a reader could not
            // tell a value that WILL self-heal on the next redeploy from one
            // that never will, and the invariant read as chronic noise.
            //
            // `AMUX_ENV_FROM_FILE` names the keys this server exported from
            // server.env, carried across the self-adoption exec. If the drifting
            // key is in it, the refresh mechanism is broken and that is a real
            // defect. If it is absent, this process lineage predates the marker:
            // its exports are indistinguishable from launchd's own environment,
            // they are deliberately left alone, and no amount of redeploying
            // clears them because self-adoption re-execs with the inherited env.
            Some(_) => {
                let ours = lookup(crate::config::ENV_FROM_FILE_MARKER)
                    .unwrap_or_default()
                    .split(',')
                    .any(|m| m.trim() == k);
                let (class, remedy) = if ours {
                    ("config-drift-despite-refresh",
                     "this key IS marked as server-exported, so ServerConfig::load should have \
                      refreshed it on the last boot and did not — a real defect in the refresh path")
                } else {
                    ("config-drift-unmarked-lineage",
                     "this process lineage predates AMUX_ENV_FROM_FILE, so the value is pinned \
                      until a REAL restart: `launchctl kickstart -k gui/$(id -u)/com.amux.server-rs`. \
                      Redeploying will not clear it — self-adoption re-execs with the inherited env")
                };
                out.push(
                    InvariantResult::fail(
                        ID,
                        format!("{k} = (server.env value)"),
                        format!("{k} = (different process value) — {remedy}"),
                    )
                    .entity(k)
                    .evidence(json!({
                        "key": k, "class": class, "server_exported": ours, "remedy": remedy,
                        "note": "values intentionally omitted — server.env holds credentials",
                    })),
                )
            }
            None => out.push(
                InvariantResult::fail(
                    ID,
                    format!("{k} present in process env"),
                    format!("{k} unset in process env"),
                )
                .entity(k)
                .evidence(json!({
                    "key": k, "class": "config-not-reaching-process",
                    "incident": "server.env flags read via std::env::var were silently dead",
                })),
            ),
        }
    }
    if out.is_empty() {
        return vec![InvariantResult::unknown(
            ID,
            "server.env unreadable or empty",
        )];
    }
    out
}

// ---------------------------------------------------------------------------
// 3. Queue liveness: a producer must have a consumer.
// ---------------------------------------------------------------------------

/// INCIDENT (twice, same week): the steering queue had three producers and NO
/// consumer — messages were stored durably and never delivered, so a lane sat
/// IDLE with 9 QUEUED, the oldest 2h6m old. Separately, auto-pickup died with
/// the Python retirement and 6 idle lanes sat on 17 dispatchable cards.
///
/// INVARIANT: a queued item must be progressing. If the oldest undelivered item
/// is older than `stale_after_s` while its target is IDLE, the consumer is not
/// running — which is a different, louder fact than "the queue is deep".
///
/// The IDLE qualifier is load-bearing: a deep queue behind a busy worker is
/// correct behaviour, and flagging it would train everyone to ignore this.
/// `dead_letter_after_s` is `steer_dead_letter_s()` — the SAME deadline the
/// reaper uses, passed in so the check stays pure. AMUX-3473: this check used
/// to fail unroutable rows after `stale_after_s` (300s) while the dead-letter
/// deliberately waits an hour, so for 55 minutes per row the invariant flagged
/// a fate the system had already scheduled — the view disagreeing with the
/// predicate of the mechanism it describes, flapping across 18 entities and
/// refiling within hours of every retirement. And `not-running` rows are
/// KEPT by design (the 2026-08-19 panic: age cannot distinguish a 6.5h outage
/// from a dead lane, and every queued row delivered on restart), so failing
/// them forever was a permanent red that trains skimming.
/// How long a message may sit behind a DELIBERATE hold before the fleet stops
/// calling that healthy. `AMUX_QUEUE_PARKED_MAX_S`, default 72h.
///
/// Not a delivery deadline and not a reap deadline: nothing is dropped when
/// this passes. It is the bound on how long amux will report a silent queue as
/// fine.
pub fn queue_parked_max_s() -> f64 {
    std::env::var("AMUX_QUEUE_PARKED_MAX_S")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v >= 3600.0)
        .unwrap_or(72.0 * 3600.0)
}

/// A QUEUE NOBODY POLICES IS NOT A HEALTHY QUEUE (AMUX-5006).
///
/// `queue_has_live_consumer` PASSES every row whose block reason is not
/// reapable, on the reasoning that "waiting is the design, so there is no
/// deadline to be past". That is correct about the REAPER and it is what made
/// the following invisible, measured on the live DB 2026-09-23:
///
/// ```text
/// 61 rows in steering_queue, 0 in flight, oldest 218.2h (9.1 days),
/// 13 lanes, every one of them lifecycle=paused
/// ```
///
/// Every one of those rows produced a PASS. The fleet reported healthy while
/// peer task callbacks, fan-out integration requests and board reminders sat
/// undelivered for over a week, and the senders — mvs-infra had 21 to ts-gke
/// alone — believed they had been delivered.
///
/// This does NOT change delivery. A paused lane is stopped on purpose and
/// `lane_block_reason` is right to hold its queue; dropping the rows would turn
/// a visible delay into silent data loss. What changes is the CLAIM: past the
/// bound, amux stops saying this is fine and names the lane, the count and the
/// age.
///
/// Deliberately separate from `queue.has_live_consumer` rather than a new arm
/// inside it. That check answers "did the reaper fail?" and the answer here is
/// no — the reaper is doing exactly what it should. Two questions, two
/// verdicts; folding them would make one of the answers wrong.
/// The one sanctioned way to drain a queue this check has just called unhealthy.
///
/// Named as a const and asserted against `request_log::ROUTE_TABLE` rather than
/// written into the prose, because a remedy the reader cannot reach is the same
/// as no remedy (ethos rule 1) and a remedy that USED to exist is worse: it
/// reads as an instruction and answers 404. The test below fails if this path
/// leaves the table, so the sentence cannot outlive the route it names.
pub(crate) const PARKED_QUEUE_REMEDY_ROUTE: &str = "/api/workers/{id}/steer";

pub fn queue_parked_behind_hold(
    items: &[QueuedItem],
    now: f64,
    max_parked_s: f64,
) -> Vec<InvariantResult> {
    const ID: &str = "queue.parked_behind_hold";
    use std::collections::HashMap;
    // Per LANE, not per row: 21 failures naming ts-gke 21 times is the nag this
    // codebase keeps re-learning about. One verdict, with the count in it.
    let mut oldest: HashMap<&str, (f64, usize, String)> = HashMap::new();
    for it in items {
        let Some(reason) = it.block_reason.as_deref() else {
            continue;
        };
        if crate::api::session_verbs::reason_is_reapable(reason) {
            continue; // the reaper owns these; queue.has_live_consumer judges them
        }
        let age = now - it.queued_at;
        let e = oldest
            .entry(it.target.as_str())
            .or_insert((0.0, 0, reason.to_string()));
        // The lane's real queue depth, not the number of items the caller
        // built. See `queued_count`.
        e.1 += it.queued_count.max(1);
        if age > e.0 {
            e.0 = age;
            e.2 = reason.to_string();
        }
    }
    let mut out: Vec<InvariantResult> = Vec::new();
    let mut lanes: Vec<_> = oldest.into_iter().collect();
    lanes.sort_by(|a, b| {
        b.1 .0
            .partial_cmp(&a.1 .0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for (lane, (age, count, reason)) in lanes {
        if age <= max_parked_s {
            out.push(InvariantResult::pass(ID).entity(lane));
            continue;
        }
        out.push(
            InvariantResult::fail(
                ID,
                format!(
                    "a message held behind '{reason}' is delivered or retired within {:.0}h",
                    max_parked_s / 3600.0
                ),
                format!(
                    "{count} message(s) parked for '{lane}' behind '{reason}', oldest {:.1}h. \
                     Nothing is being dropped and nothing will deliver until the hold clears; \
                     the sender has been told via steering.undelivered and cannot act on it. \
                     On resume each row arrives stamped with its age (AMUX-5013), so a \
                     nine-day-old request is not read as current. Clearing it is a human's \
                     call: resume '{lane}', or DELETE {} with {{\"include_system\":true}}. \
                     The flag is not optional here: rows parked behind a hold are amux's \
                     own (task callbacks, board pushes), and a clear-all without it spares \
                     every one of them and answers cleared:0.",
                    age / 3600.0,
                    PARKED_QUEUE_REMEDY_ROUTE.replace("{id}", lane),
                ),
            )
            .entity(lane),
        );
    }
    out
}

pub fn queue_has_live_consumer(
    items: &[QueuedItem],
    now: f64,
    stale_after_s: f64,
    dead_letter_after_s: f64,
) -> Vec<InvariantResult> {
    const ID: &str = "queue.has_live_consumer";
    let mut out = Vec::new();
    for it in items {
        let age = now - it.queued_at;
        if age <= stale_after_s {
            // Recently queued: a normal delivery tick has not elapsed yet.
            out.push(InvariantResult::pass(ID).entity(&it.target));
            continue;
        }
        match it.block_reason.as_deref() {
            // A reason the reaper will NEVER act on. Waiting is the design, so
            // there is no deadline to be past and nothing for the reaper to
            // have failed at (AMUX-3814).
            //
            // This arm exists because the one below claimed the reaper had
            // failed on `rate-limited` rows, which the reaper deliberately
            // never reaps: 56 failing evaluations over 8 days on a lane doing
            // exactly the right thing. `not-running` used to be special-cased
            // here by name and is now covered by the same predicate the reaper
            // uses, so the next reason cannot re-break it the way AMUX-3473's
            // enumerate-don't-share fix let this one through.
            Some(reason) if !crate::api::session_verbs::reason_is_reapable(reason) => {
                out.push(InvariantResult::pass(ID).entity(&it.target));
            }
            // no-env-file / archived: the dead-letter reaper OWNS this row's
            // fate. Inside its deadline the wait is sanctioned; PAST it, the
            // reaper failed to reap — a real wedge, and the louder fact.
            Some(reason) => {
                if age <= dead_letter_after_s {
                    out.push(InvariantResult::pass(ID).entity(&it.target));
                } else {
                    out.push(
                        InvariantResult::fail(
                            ID,
                            format!(
                                "an unroutable row is dead-lettered within {dead_letter_after_s:.0}s"
                            ),
                            format!(
                                "undelivered for {age:.0}s, {:.0}s PAST the dead-letter deadline; \
                                 target is UNROUTABLE ({reason}) and the reaper did not reap it",
                                age - dead_letter_after_s
                            ),
                        )
                        .entity(&it.target)
                        .evidence(json!({
                            "target": it.target, "age_s": age, "queue": it.queue,
                            "class": "dead-letter-wedged",
                            "block_reason": reason,
                            "dead_letter_after_s": dead_letter_after_s,
                            "fix": "the reaper (steer_dead_letter_verdict path) should have \
                                    moved this row to steering_history; find out why it did not",
                        })),
                    );
                }
            }
            // A live consumer sitting IDLE with an old item in front of it is
            // the original producer-without-consumer incident: it is not draining.
            // A live consumer sitting IDLE with an old item in front of it is
            // the original producer-without-consumer incident: it is not
            // draining.
            //
            // AMUX-3572: measure that against WHEN IT WENT IDLE, not against
            // when the row was queued. Those are different clocks, and this
            // check's own `expected` string names the first one ("within 300s
            // of the target going idle") while the code used the second. For a
            // lane whose turns routinely exceed 300s the age is already past
            // the threshold before it goes idle, so the check fired on the
            // instant of every busy->idle transition and cleared as soon as
            // delivery ran seconds later. That produced 629 occurrences for
            // one lane and an auto-filed card describing an incident that had
            // already healed, which cost a session an investigation. A queue
            // behind a lane that was busy the whole time is the queue WORKING.
            //
            // `idle_since` missing while `target_idle` is true means the report
            // carried no timestamp: fall back to the queued clock rather than
            // passing, so a genuinely stuck consumer is never silently excused.
            None if it.target_idle => {
                let idle_for = it
                    .idle_since
                    .map(|s| now - s.max(it.queued_at))
                    .unwrap_or(age);
                if idle_for <= stale_after_s {
                    // Idle, but not for long enough to have drained yet.
                    out.push(InvariantResult::pass(ID).entity(&it.target));
                } else {
                    out.push(
                        InvariantResult::fail(
                            ID,
                            format!(
                                "queued item delivered within {stale_after_s:.0}s of the target going idle"
                            ),
                            format!(
                                "undelivered for {idle_for:.0}s of IDLE time \
                                 (queued {age:.0}s ago)"
                            ),
                        )
                        .entity(&it.target)
                        .evidence(json!({
                            "target": it.target, "queue": it.queue,
                            // Both clocks, always, so the next occurrence says
                            // which one it tripped on without anyone re-deriving
                            // it from the source (ethos rule 4).
                            "age_s": age,
                            "idle_for_s": idle_for,
                            "idle_since": it.idle_since,
                            "measured_against": if it.idle_since.is_some() {
                                "idle_since"
                            } else {
                                "queued_at (report carried no timestamp)"
                            },
                            "class": "producer-without-consumer",
                            "incident": "steering queue had 3 producers and no consumer; auto-pickup \
                                         died with the python retirement",
                        })),
                    );
                }
            }
            // A deep queue behind a BUSY worker (routable, not idle) is correct
            // -- UNLESS the pane itself shows the lane parked at a selector
            // (AF-219): the report says "active" because a turn blocked on a
            // human never ends, so nothing here can tell "genuinely busy" from
            // "waiting on a person" without the scrape. That is the missing
            // state cell; this is the narrow fix (option 3 of 3 on the card),
            // not a new report vocabulary cell (option 1, not built here).
            None if it.target_selector_wait && age > stale_after_s => out.push(
                InvariantResult::fail(
                    ID,
                    format!(
                        "a queue behind a lane reporting 'active' drains within {stale_after_s:.0}s, \
                         or the lane is genuinely busy"
                    ),
                    format!(
                        "undelivered for {age:.0}s; the report says active but the pane shows the \
                         lane parked at a selector, waiting on a HUMAN decision -- not a turn that \
                         will end on its own"
                    ),
                )
                .entity(&it.target)
                .evidence(json!({
                    "target": it.target, "queue": it.queue, "age_s": age,
                    "class": "waiting-on-human",
                    "incident": "AF-219: a lane parked on a human decision reads as an ordinary \
                                 busy worker because 'active' reports have no staleness bound and \
                                 no cell for 'waiting on a person'",
                })),
            ),
            None => out.push(InvariantResult::pass(ID).entity(&it.target)),
        }
    }
    if out.is_empty() {
        out.push(InvariantResult::pass(ID));
    }
    out
}

#[derive(Debug, Clone)]
pub struct QueuedItem {
    pub queue: String,
    pub target: String,
    pub queued_at: f64,
    pub target_idle: bool,
    /// Why the target is not a deliverable consumer right now, taken from the
    /// SHARED delivery predicate `lane_block_reason` (`no-env-file` /
    /// `not-running` / `archived`), or `None` when the target is a live lane.
    /// Without it the check could not tell an unroutable ghost from an
    /// idle-but-lagging consumer (AMUX-3084 / AMUX-3111).
    pub block_reason: Option<String>,
    /// HOW MANY rows this lane has queued, not how many items the caller built.
    ///
    /// The monitor groups the queue per lane (`GROUP BY session`), so `items`
    /// holds ONE entry per lane however deep that lane's queue is. Counting
    /// entries therefore always yields 1, which is a constant wearing a
    /// measurement's clothes — `queue.parked_behind_hold` shipped saying
    /// "1 message(s) parked for 'ts-gke'" while steering_queue held 21.
    ///
    /// Defaults to 1 so the older constructors keep their meaning: one item,
    /// one row.
    pub queued_count: usize,
    /// When the target last REPORTED itself idle, if it is idle now. The idle
    /// branch below measures against this rather than against `queued_at`,
    /// because those are different clocks and only one of them matches what the
    /// check claims to test (AMUX-3572).
    pub idle_since: Option<f64>,
    /// True when a live pane scrape shows the target parked at a selector
    /// (AskUserQuestion, a menu — `detect_claude_status == "waiting"`, rate-limit
    /// menus excluded since those already carry their own `block_reason`), taken
    /// at the SAME moment as `target_idle`. Only meaningful when `block_reason`
    /// is `None` and `target_idle` is false: that is the one combination the
    /// report vocabulary cannot name (AF-219) — the report says "active" because
    /// a turn blocked on a human never ends, so the Stop hook that would flip it
    /// to idle never fires, and `active` has no staleness bound the way `idle`
    /// does. Without this field a lane parked on a human decision reads as an
    /// ordinary busy worker with a draining queue, and the sender is never told
    /// their message is stuck.
    pub target_selector_wait: bool,
}

// ---------------------------------------------------------------------------
// 4. Status truth: the card must agree with the pane.
// ---------------------------------------------------------------------------

/// INCIDENT (AMUX-2646): `amux-rust` showed `idle` on its card while its pane
/// read `esc to interrupt`. Its self-report was a fabricated
/// `{"state":"idle","source":"stop-hook-test"}` written by a hand-run hook
/// test onto a live lane, and the derivation's asymmetric freshness rule says
/// an `idle` report never decays — so nothing in the system could disagree
/// with it. A human spotted it by looking at a terminal.
///
/// INVARIANT: a lane whose pane is unambiguously mid-turn is not reported
/// `idle`. Two sources of truth — the derived card status and the physical
/// pane — and this is the seam between them, which is precisely where no
/// component health check ever looks: the report store was healthy, the
/// derivation was healthy, the pane was healthy, and they disagreed.
///
/// This is the check that would have caught it in seconds. It is cheap enough
/// to run on the monitor tick because the caller only probes lanes that
/// painted recently — a lane that has not painted cannot be mid-turn.
pub fn status_agrees_with_pane(lanes: &[LaneTruth]) -> Vec<InvariantResult> {
    const ID: &str = "status.agrees_with_pane";
    let mut out = Vec::new();
    for l in lanes {
        // Only ONE direction is a contradiction. A card reading `active` over
        // a quiet pane is not: a lane can be legitimately mid-turn with
        // nothing painting (a long tool call, a subagent), and flagging it
        // would fire constantly and train everyone to ignore this.
        // GRACE (AMUX-3474): only a disagreement that has AGED is a
        // contradiction. A fresh idle report under a working pane is the
        // routine turn-boundary race — Stop landed, the next steered prompt
        // began, its prompt-hook report is in flight — and this class filed
        // ~100 per-entity cards over weeks, flapping healed-by-read-time
        // every time. 120s keeps the incident this check exists for
        // (AMUX-2646's fabricated report was HOURS old) and the dropped-report
        // case (a lost prompt-hook report ages past the grace within two
        // minutes of real work, still fires, still files — and a dropped
        // report IS worth a card). The dominant drop producer, reports fired
        // into a 10s restart window, died with AMUX-3458's exec adoption;
        // this grace covers the residue.
        // AMUX-4220: the raw hook report may be ignored entirely. Codex's
        // structured boundary then owns both the status and its race window.
        // Keep the actual derivation in the incident; a stale stop-hook must
        // not be presented as the cause of a different signal's decision.
        let decided_by = l.status_explain["decided_by"].as_str().unwrap_or("unknown");
        let idle_signal_age_s = if decided_by == "codex_rollout" {
            l.status_explain["codex_rollout"]["age_s"]
                .as_f64()
                .unwrap_or(l.report_age_s)
        } else {
            l.report_age_s
        };
        if l.pane_says_working && l.status == "idle" && idle_signal_age_s > 120.0 {
            out.push(
                InvariantResult::fail(
                    ID,
                    "a lane whose pane is mid-turn is not reported idle",
                    format!(
                        "card={} while the pane shows work (decided_by={} idle_signal_age={:.0}s; report={} age={:.0}s source={})",
                        l.status, decided_by, idle_signal_age_s, l.report_state, l.report_age_s, l.report_source
                    ),
                )
                .entity(&l.name)
                .evidence(json!({
                    "session": l.name,
                    "card_status": l.status,
                    "pane_says_working": true,
                    "report_state": l.report_state,
                    "report_age_s": l.report_age_s,
                    "report_source": l.report_source,
                    "report_origin": l.report_origin,
                    "decided_by": decided_by,
                    "idle_signal_age_s": idle_signal_age_s,
                    "status_explain": l.status_explain,
                    "class": "derived-idle-disagrees-with-working-pane",
                })),
            );
        } else {
            out.push(InvariantResult::pass(ID).entity(&l.name));
        }
    }
    if out.is_empty() {
        // No lane painted inside the probe window. That is a real answer on a
        // quiet fleet, not a broken probe: the caller only enumerates lanes it
        // could actually read.
        out.push(InvariantResult::pass(ID));
    }
    out
}

/// The SHARPER contradiction `status_agrees_with_pane` deliberately declines to
/// flag. That check won't call `active` over a quiet pane a fault, because a
/// lane can be legitimately mid-turn with nothing painting (a long tool call, a
/// subagent). But when the harness ITSELF freshly reported `idle` — the main
/// turn stopped — and the pane is not generating, a derived `active` is not
/// "mid-turn with nothing painting": it is amux OVERRIDING the authoritative
/// self-report, the exact inversion of the D1 rule that a fresh report wins.
///
/// INCIDENT (AMUX-3047, 2026-08-13, the owner "says working but it appears done"):
/// the subagent contradiction in `derive_status` flipped idle->active off a 240s
/// subagent-mtime window with NO report-age gate, so a lane whose stop-hook had
/// posted `idle` ~30s earlier read WORKING for up to four minutes. The root fix
/// gates that flip on report age like the pane contradictions already were; THIS
/// is the log-signal that makes the next instance of the class — any path that
/// derives `active` while a fresh idle self-report AND a non-generating pane both
/// say otherwise — self-announce in /api/health/invariants, instead of waiting
/// for a human to notice a stale badge (the two-fixes rule).
pub fn status_contradicts_fresh_idle_report(lanes: &[LaneTruth]) -> Vec<InvariantResult> {
    const ID: &str = "status.contradicts_fresh_idle_report";
    // Same window as the derivation's `contradiction_window` (D4: policy in
    // config, not baked in). A report younger than this is the authority; a
    // derived `active` over it, with a quiet pane, means the report was
    // overridden.
    let window = std::env::var("AMUX_IDLE_CONTRADICTION_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60.0);
    let mut out = Vec::new();
    for l in lanes {
        let fresh_idle = l.report_state == "idle" && l.report_age_s < window;
        if l.status == "active" && fresh_idle && !l.pane_says_working {
            out.push(
                InvariantResult::fail(
                    ID,
                    "a lane with a fresh idle self-report and a quiet pane is derived active",
                    format!(
                        "status=active while the harness reported idle {:.0}s ago \
                         (< {:.0}s window, source={}) and the pane is not generating",
                        l.report_age_s, window, l.report_source
                    ),
                )
                .entity(&l.name)
                .evidence(json!({
                    "session": l.name,
                    "derived_status": l.status,
                    "report_state": l.report_state,
                    "report_age_s": l.report_age_s,
                    "report_source": l.report_source,
                    "report_origin": l.report_origin,
                    "pane_says_working": l.pane_says_working,
                    "window_s": window,
                    "class": "derived-status-overrides-fresh-self-report",
                    "incident": "AMUX-3047: the subagent contradiction flipped \
                                 idle->active off a 240s mtime window with no \
                                 report-age gate, so a stopped lane read WORKING \
                                 for up to four minutes",
                })),
            );
        } else {
            out.push(InvariantResult::pass(ID).entity(&l.name));
        }
    }
    if out.is_empty() {
        // Same reasoning as status_agrees_with_pane: no lane painted inside the
        // probe window is a real answer on a quiet fleet, not a broken probe.
        out.push(InvariantResult::pass(ID));
    }
    out
}

/// One lane's two sources of truth, side by side.
#[derive(Debug, Clone)]
pub struct LaneTruth {
    pub name: String,
    /// What the card says (the derived status).
    pub status: String,
    /// Captured by the same derivation, at evaluation time, not reconstructed
    /// later after the pane or winning signal has changed.
    pub status_explain: serde_json::Value,
    /// What the pane says — computed with the SAME detectors the derivation
    /// uses, so the check and the mechanism cannot disagree about what
    /// "working" means.
    pub pane_says_working: bool,
    pub report_state: String,
    pub report_age_s: f64,
    pub report_source: String,
    pub report_origin: String,
}

// ---------------------------------------------------------------------------
// 5. The report control plane is UP: self-reports are landing at all.
// ---------------------------------------------------------------------------

/// INCIDENT (2026-08-13): the owner reported worker status "inaccurate/delayed"
/// fleet-wide. Root cause: `endpoint.json.legacy_port` went `null` when the 8822
/// bind was dropped, so the Stop/PostToolUse/UserPromptSubmit report hooks baked
/// into ~48 pre-cutover lanes stopped rewriting their stale inherited `AMUX_URL`
/// and POSTed every state report to the dead port — silently (`>/dev/null 2>&1;
/// exit 0`). Measured: 0 of 48 running lanes had a fresh self-report; status
/// fell back entirely to terminal scraping (the D1 path the report endpoint
/// exists to demote). NOTHING in amux surfaced it — the human noticed the
/// symptom, which is exactly the failure the two-fixes rule forbids.
///
/// INVARIANT: on a fleet of any real size, SOMEONE is always at a turn boundary,
/// so the FRESHEST self-report across all running lanes is minutes old, not
/// hours. The discriminator is the FLEET MINIMUM, not any per-lane age: an idle
/// lane legitimately reports once on Stop and then goes quiet for hours (the
/// derivation's asymmetric-freshness rule), so a single stale lane proves
/// nothing — but the youngest report across the WHOLE fleet being hours old
/// means the report control plane is down for everyone at once.
///
/// Gated on `>= min_lanes` running lanes so a one- or two-lane box, where a
/// genuine quiet spell is plausible, reads `Unknown` rather than crying wolf.
pub fn self_reports_landing(
    lanes: &[LaneReport],
    min_lanes: usize,
    max_freshest_s: f64,
) -> Vec<InvariantResult> {
    const ID: &str = "session.self_reports_landing";
    if lanes.len() < min_lanes {
        return vec![InvariantResult::unknown(
            ID,
            format!(
                "only {} running lane(s) (< {min_lanes}) — too few to distinguish a dead \
                 report hook from a genuinely quiet fleet",
                lanes.len()
            ),
        )];
    }
    // Youngest report across the whole fleet, and who it belongs to. A lane with
    // NO report at all contributes nothing to the minimum (it cannot lower it),
    // which is correct: one never-reporting lane is not the fleet-wide outage
    // this catches — a dark fleet minimum is.
    let mut freshest = f64::INFINITY;
    let mut freshest_name = String::new();
    let mut with_report = 0usize;
    for l in lanes {
        if let Some(age) = l.report_age_s {
            with_report += 1;
            if age < freshest {
                freshest = age;
                freshest_name = l.name.clone();
            }
        }
    }
    if with_report == 0 {
        // Not one running lane has EVER reported: the control plane is fully
        // down, not merely quiet.
        return vec![InvariantResult::fail(
            ID,
            format!("at least one of {} running lanes reporting", lanes.len()),
            format!(
                "0 of {} running lanes have any self-report — report hooks are not landing",
                lanes.len()
            ),
        )
        .evidence(json!({
            "running_lanes": lanes.len(),
            "lanes_with_report": 0,
            "class": "report-control-plane-down",
            "incident": "2026-08-13: endpoint.json.legacy_port went null; baked-in report \
                         hooks POSTed to the dead 8822 and failed silently",
            "likely_cause": "endpoint.json legacy_port/retired_ports not naming the port \
                             pre-cutover sessions carry — status is running blind on pane-scrape",
        }))];
    }
    // AGE ALONE CANNOT TELL A QUIET FLEET FROM A DEAD HOOK (AMUX-4917), and
    // for 166 evaluations this read one as the other. "Freshest report across
    // the fleet" measures HOW RECENTLY ANY LANE WORKED, because an idle lane's
    // last report is its stop-hook and then ages forever by design. So a fleet
    // that simply went quiet for an hour tripped this while perfectly healthy.
    //
    // Measured 2026-09-22 with hooks demonstrably working: the active lane's
    // report was 9s old and idle lanes ranged to 6,909s. The 2026-09-20
    // occurrence was 3,679s against a 3,600s threshold, 79 seconds over, and
    // the freshest belonged to a lane that had itself been idle over an hour.
    //
    // The discriminator is what the last report SAID. A lane whose last report
    // says `active` emits on every tool use, so a stale one is a hook that died
    // mid-turn, and that is the real fault this exists to catch.
    let stale_active: Vec<(&str, f64)> = lanes
        .iter()
        .filter(|l| l.last_state == "active")
        .filter_map(|l| l.report_age_s.map(|age| (l.name.as_str(), age)))
        .filter(|(_, age)| *age > max_freshest_s)
        .collect();
    // NAME THE AGE BESIDE THE LANE, so the reader does not re-derive it from
    // the threshold. A pre-existing test requires this and caught its absence.
    let stale_named = stale_active
        .iter()
        .map(|(n, age)| format!("{n} {age:.0}s"))
        .collect::<Vec<_>>()
        .join(", ");
    if !stale_active.is_empty() {
        return vec![InvariantResult::fail(
            ID,
            format!("a lane reporting `active` self-reports within {max_freshest_s:.0}s"),
            format!(
                "{} of {} running lanes last reported `active` but have not reported in over \
                 {max_freshest_s:.0}s ({}) — their hooks stopped mid-turn, so status for them is \
                 on pane-scrape",
                stale_active.len(),
                lanes.len(),
                stale_named
            ),
        )
        .evidence(json!({
            "running_lanes": lanes.len(),
            "lanes_with_report": with_report,
            "stale_active_lanes": stale_active
                .iter()
                .map(|(n, age)| json!({"lane": n, "report_age_s": age}))
                .collect::<Vec<_>>(),
            "freshest_report_age_s": freshest,
            "freshest_lane": freshest_name,
            "threshold_s": max_freshest_s,
            "class": "report-control-plane-down",
            "incident": "2026-08-13: baked-in report hooks POSTed to the dead 8822 silently; \
                         0/48 fresh self-reports, worker status inaccurate/delayed",
        }))];
    }
    if freshest > max_freshest_s {
        // UNKNOWN, NOT PASS and not FAIL. Every report is stale and not one
        // lane claims to be working, which is exactly what a quiet fleet and a
        // dead control plane both look like from here. Saying which is missing
        // is the honest answer; asserting either would be a guess.
        return vec![InvariantResult::unknown(
            ID,
            format!(
                "freshest report across {} running lanes is {freshest:.0}s old (from \
                 {freshest_name}), but no lane's last report says `active` — an idle lane stops \
                 reporting by design, so a quiet fleet and a dead hook are indistinguishable \
                 until some lane is mid-turn",
                lanes.len()
            ),
        )
        .evidence(json!({
            "running_lanes": lanes.len(),
            "lanes_with_report": with_report,
            "freshest_report_age_s": freshest,
            "freshest_lane": freshest_name,
            "threshold_s": max_freshest_s,
            "missing_condition": "no running lane last reported `active`",
        }))];
    }
    vec![InvariantResult::pass(ID).evidence(json!({
        "running_lanes": lanes.len(),
        "lanes_with_report": with_report,
        "freshest_report_age_s": freshest,
        "freshest_lane": freshest_name,
    }))]
}

/// One running lane's self-report age, `None` when the lane has never reported.
#[derive(Debug, Clone)]
pub struct LaneReport {
    pub name: String,
    pub report_age_s: Option<f64>,
    /// AMUX-4917: what that last report SAID the lane was doing.
    ///
    /// Age alone cannot tell a quiet fleet from a dead hook. An ACTIVE lane
    /// reports every tool use, so a stale report from one is a hook that died
    /// mid-turn. An IDLE lane's last report was its stop-hook and then ages
    /// indefinitely by design, which is health, not an outage.
    ///
    /// Empty when the lane has never reported, which the `with_report == 0`
    /// arm handles separately and still treats as a real outage.
    pub last_state: String,
}

// ---------------------------------------------------------------------------
// 5b. A registered, non-archived lane actually has a live tmux session.
// ---------------------------------------------------------------------------

/// INCIDENT this closes (AMUX-48, 2026-08-31): INIT-1 (closed 2026-08-30,
/// "amux.service KillMode=mixed kills the whole tmux fleet on every deploy")
/// fixed the RESTART path (`KillMode=process` — a deploy or reboot no longer
/// SIGKILLs the tmux fleet's cgroup), but its own log named a second
/// deliverable that was never actually built: nothing catches a session
/// dying any OTHER way — an OOM kill of the pane, a manual `tmux
/// kill-session`, a crash inside the pane — until a human happens to read
/// the dashboard. Confirmed missing by grepping this file for the very
/// check INIT-1's log describes, and finding nothing.
///
/// INVARIANT: every registered, non-archived lane (`all_lane_names()` — the
/// SAME enumeration `amux start-all`/the sessions list/the ghost-rescue
/// sweep all already use, chosen deliberately so this cannot disagree with
/// them about what "registered" means) has a live tmux session, probed with
/// the SAME `is_running()` `/api/sessions` itself trusts — not a bespoke
/// `has-session` call that could drift from what the rest of the system
/// already calls "running."
///
/// TWO signals exclude a lane upstream, in `all_lane_names()` itself, and
/// this paragraph used to name only one. `CC_ARCHIVED="1"` is the parked
/// signal (`start_session` refuses to start an archived lane with "wake it
/// first" rather than silently starting it). `CC_PAUSED="1"` is the second,
/// and it is not a rounding error: measured 2026-09-17, of 140 lane env
/// files 85 are archived and 37 are paused, so the paused set is 26% of the
/// fleet and more than twice the 18 lanes this check actually judges.
///
/// Saying "the one sanctioned signal" mattered because it is a claim about
/// the PREDICATE. A reader auditing this check would conclude paused lanes
/// are judged and their absence from the results is a coverage bug. They are
/// excluded on purpose, and the count reconciles exactly: 140 - 85 - 37 = 18
/// evaluated, all passing.
///
/// So a lane reaching this check at all already means nothing said it was
/// supposed to be stopped.
pub fn registered_lanes_are_running(lanes: &[LaneRunState]) -> Vec<InvariantResult> {
    const ID: &str = "session.registered_lane_is_running";
    let mut out = Vec::new();
    for l in lanes {
        if l.is_running {
            out.push(InvariantResult::pass(ID).entity(&l.name));
        } else if l.registered_age_s.is_some_and(|a| a < NEW_LANE_START_GRACE_S)
            && l.held.is_some_and(|h| h.open == 0)
        {
            out.push(InvariantResult::pass(ID).entity(&l.name).evidence(json!({
                "session": l.name, "not_running": true, "registered_age_s": l.registered_age_s,
                "within_new_lane_grace_s": NEW_LANE_START_GRACE_S,
                "note": "registered moments ago and holding no cards: a lane is registered before it is started",
            })));
        } else {
            out.push(
                InvariantResult::fail(
                    ID,
                    "a registered, non-archived lane has a live tmux session",
                    format!(
                        "{} is registered and not archived, but is_running() — the same \
                         probe /api/sessions itself trusts — says it is not running{}",
                        l.name,
                        held_clause(l.held)
                    ),
                )
                .entity(&l.name)
                .evidence(json!({
                    "session": l.name,
                    "class": "session-died-silently",
                    "held_open_cards": l.held.map(|h| h.open),
                    "held_doing_cards": l.held.map(|h| h.doing),
                    "held_measured": l.held.is_some(),
                    "incident": "AMUX-48/INIT-1: INIT-1 fixed the deploy-restart path via \
                                 KillMode=process, but named a second, never-built half — \
                                 catching a session that died some OTHER way (OOM, manual \
                                 kill, crash). This is that check.",
                    "fix": "amux start <name>, or amux start-all for the whole fleet",
                })),
            );
        }
    }
    if out.is_empty() {
        // Zero registered lanes is a real, if unusual, state (a fresh box) —
        // not evidence the probe itself is broken.
        out.push(InvariantResult::pass(ID));
    }
    out
}

/// WHAT A DEAD LANE IS SITTING ON (AMUX-4949).
///
/// "Registered but not running" is the symptom; it does not say whether the
/// registration is harmless. A dead lane holding nothing is cleanup. A dead
/// lane holding a card in `doing` is work CLAIMED by a worker that does not
/// exist, and nothing else on the board will pick it up.
///
/// Measured 2026-09-23: six lanes failed this check at once, holding 18 open
/// cards between them, two of those claimed as in progress — and two other
/// failing lanes held nothing at all. The verdict could not tell those apart,
/// so triage meant re-deriving it by hand every time. It had already recurred
/// once (AMUX-4903 -> AMUX-4949).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldWork {
    pub open: i64,
    pub doing: i64,
}

/// The clause naming what the dead lane holds, or NOTHING when it was not
/// measured.
///
/// Silence rather than a zero on the unmeasured path: `held 0 cards` for a
/// query that never ran is the shape ethos rule 4 exists to forbid, and the
/// honest form of having nothing to say is saying nothing.
fn held_clause(held: Option<HeldWork>) -> String {
    match held {
        None => String::new(),
        Some(h) if h.open == 0 => ", and it holds no open cards".to_string(),
        Some(h) if h.doing == 0 => {
            format!(
                ", and it holds {} open card(s), none claimed as in progress",
                h.open
            )
        }
        Some(h) => format!(
            ", and it holds {} open card(s), {} of them CLAIMED AS IN PROGRESS by a worker \
             that is not running",
            h.open, h.doing
        ),
    }
}

/// One registered lane's expected-vs-actual running state.
#[derive(Debug, Clone)]
pub struct LaneRunState {
    pub name: String,
    pub is_running: bool,
    /// Open board cards this lane holds. `None` when the board could not be
    /// read: a 0 there would read as "holds nothing" for a query that never
    /// ran, which is the distinction the verdict exists to make.
    pub held: Option<HeldWork>,
    /// Seconds since the lane's env file was created, when the filesystem
    /// says. A lane is registered before it is started, so a new one reads
    /// "not running" until its start runs (AF-1105).
    pub registered_age_s: Option<i64>,
}

/// How long a just-registered lane holding no cards may be not running before
/// it is a finding (AF-1105: mixpeek-design-review was registered at 12:34Z,
/// started at 12:41Z, and filed as a dead lane in between).
pub const NEW_LANE_START_GRACE_S: i64 = 900;

// ---------------------------------------------------------------------------
// 5d. A pane's whole systemd scope got OOM-killed — the session, not the build.
// ---------------------------------------------------------------------------

/// INCIDENT (AMUX-70, 2026-09-01): a `cargo clippy` run directly in an
/// interactive amux pane got OOM-killed. Confirmed via `journalctl --user`:
/// every process in that pane — the Claude Code session itself included —
/// shares ONE systemd scope, `tmux-spawn-<uuid>.scope`. Systemd does not
/// reap just the offending process; it marks the WHOLE SCOPE `Failed with
/// result 'oom-kill'`, and whatever supervises the pane tears it down and
/// starts a brand-new one. The entire interactive session restarted
/// mid-conversation — with every in-flight background task orphaned and
/// nothing in the session's own view pointing at OOM as the cause (it
/// surfaces only as "stopped ... may have been stopped via agent
/// teardown"). `scripts/safe-cargo.sh` is the fix for NEW local cargo runs
/// (isolates them in their own scope); this check is the log signal for
/// when the fix wasn't used — the class of incident a sweep should catch,
/// per this repo's own two-fix rule.
///
/// INVARIANT: no `tmux-spawn-*.scope` should show `Failed with result
/// 'oom-kill'` in the recent systemd journal. A hit means some pane's
/// entire session was just killed by memory pressure, not merely a
/// process inside it.
///
/// Takes pre-fetched journal lines rather than shelling out itself, so the
/// check is a pure function over its own negative control below — the
/// gatherer (`monitor.rs`) owns calling `journalctl`.
pub fn no_pane_scope_oom_kills(journal_lines: &[String]) -> Vec<InvariantResult> {
    const ID: &str = "session.pane_scope_not_oom_killed";
    let hits: Vec<&String> = journal_lines
        .iter()
        .filter(|l| l.contains("tmux-spawn-") && l.contains("Failed with result 'oom-kill'"))
        .collect();
    if hits.is_empty() {
        return vec![InvariantResult::pass(ID)];
    }
    hits.into_iter()
        .map(|line| {
            InvariantResult::fail(
                ID,
                "no interactive pane's systemd scope was OOM-killed recently",
                format!(
                    "journalctl shows a tmux-spawn scope failed with oom-kill — an \
                     interactive session (not just a build process inside it) was just \
                     killed and respawned: {line}"
                ),
            )
            .evidence(json!({
                "journal_line": line,
                "class": "pane-scope-oom-kill",
                "incident": "AMUX-70: a process OOM-killed inside an interactive pane's \
                             systemd scope takes the WHOLE PANE down, not just itself. \
                             scripts/safe-cargo.sh isolates new local cargo runs; this \
                             fired because something (cargo run bare, or another \
                             memory-heavy process) wasn't isolated.",
                "fix": "run local cargo through scripts/safe-cargo.sh, or offload to \
                        remote hardware entirely — see CLAUDE.md's offload-builds \
                        convention",
            }))
        })
        .collect()
}

#[cfg(test)]
mod amux4660_lane_population_tests {
    /// AMUX-4660: pin WHICH lanes `session.registered_lane_is_running` judges.
    ///
    /// `all_lane_names()` is the single enumeration behind six call sites
    /// (this check, board_drive twice, status_history, telegram_poll twice),
    /// and its own comment says why that matters: "a lane visible to one loop
    /// and invisible to the other is precisely how a fleet-wide job silently
    /// stops covering part of the fleet." It had no test.
    ///
    /// WHY IT NEEDED ONE, concretely. This check's docstring claimed
    /// `CC_ARCHIVED` was "the one sanctioned" exclusion signal. There are two,
    /// and the second is not marginal: measured 2026-09-17 on 140 lane env
    /// files, 85 archived and 37 paused, leaving 18 judged. A reader auditing
    /// the check against that comment would see 37 registered, not-running
    /// lanes absent from the results and read it as a coverage bug.
    ///
    /// The quoting is part of the contract and was the thing that fooled me:
    /// the files hold `CC_ARCHIVED="1"`, so a probe grepping for
    /// `^CC_ARCHIVED=1` matches nothing and reports a clean fleet.
    #[test]
    fn archived_and_paused_lanes_are_both_excluded_from_the_judged_set() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let dir = home.path().join("sessions");
        std::fs::create_dir_all(&dir).unwrap();

        // Written in the REAL on-disk shape, quotes included.
        std::fs::write(dir.join("live-one.env"), "CC_DIR=\"/tmp\"\n").unwrap();
        std::fs::write(
            dir.join("live-two.env"),
            "CC_DIR=\"/tmp\"\nCC_ARCHIVED=\"0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("is-archived.env"),
            "CC_DIR=\"/tmp\"\nCC_ARCHIVED=\"1\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("is-paused.env"),
            "CC_DIR=\"/tmp\"\nCC_PAUSED=\"1\"\n",
        )
        .unwrap();

        let names = crate::api::session_verbs::all_lane_names();

        assert!(
            names.contains(&"live-one".to_string()),
            "a plain registered lane must be judged; got {names:?}"
        );
        assert!(
            names.contains(&"live-two".to_string()),
            "CC_ARCHIVED=\"0\" is not archived; got {names:?}"
        );
        assert!(
            !names.contains(&"is-archived".to_string()),
            "an archived lane must not be judged; got {names:?}"
        );
        // THE CLAUSE THE DOCSTRING USED TO OMIT. Without it a paused lane is
        // reported as a dead registered lane, once per evaluation, forever.
        assert!(
            !names.contains(&"is-paused".to_string()),
            "a PAUSED lane must not be judged; got {names:?}"
        );
        assert_eq!(names.len(), 2, "exactly the two live lanes: {names:?}");
    }
}

#[cfg(test)]
mod pane_scope_oom_kill_tests {
    use super::*;

    /// Negative control (AMUX-2624): the exact journal line shape confirmed
    /// live on 2026-09-01 (journalctl --user, this session's own incident) —
    /// rebuilt here so the check can be shown FAILING on the real specimen,
    /// not a paraphrase.
    #[test]
    fn detects_the_2026_09_01_pane_scope_oom_kill() {
        let lines = vec![
            "Sep 01 09:22:32 dev systemd[121]: tmux-spawn-006a872a-28cc-4c3c-878c-7bd85667b915.scope: A process of this unit has been killed by the OOM killer.".to_string(),
            "Sep 01 09:22:35 dev systemd[121]: tmux-spawn-006a872a-28cc-4c3c-878c-7bd85667b915.scope: Failed with result 'oom-kill'.".to_string(),
            "Sep 01 09:22:35 dev systemd[121]: tmux-spawn-006a872a-28cc-4c3c-878c-7bd85667b915.scope: Consumed 3min 31.106s CPU time, 3.7G memory peak.".to_string(),
        ];
        let results = no_pane_scope_oom_kills(&lines);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, Status::Fail);
        assert_eq!(results[0].evidence["class"], "pane-scope-oom-kill");
    }

    /// An OOM kill of some OTHER unit (a service, not a pane) must not fire —
    /// this check is specifically about interactive SESSIONS dying, not
    /// every OOM kill on the box.
    #[test]
    fn an_unrelated_services_oom_kill_does_not_fire() {
        let lines = vec![
            "Sep 01 08:54:28 dev systemd[121]: some-other.service: A process of this unit has been killed by the OOM killer.".to_string(),
            "Sep 01 08:54:28 dev systemd[121]: some-other.service: Failed with result 'oom-kill'.".to_string(),
        ];
        let results = no_pane_scope_oom_kills(&lines);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, Status::Pass);
    }

    #[test]
    fn clean_journal_passes() {
        let lines =
            vec!["Sep 01 09:20:50 dev systemd[121]: Starting amux-builder.service".to_string()];
        let results = no_pane_scope_oom_kills(&lines);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, Status::Pass);
    }
}

// ---------------------------------------------------------------------------
// 6. Shared-checkout git guard: does the running hook match its committed source?
// ---------------------------------------------------------------------------

/// INCIDENT (AMUX-3033): `~/.amux/hooks/git-shared-guard.py` — the PreToolUse
/// Bash hook that gates git in shared checkouts on EVERY tool call, fleet-wide —
/// was a 32KB runtime file with no source in the repo. It could not be reviewed,
/// diffed, or rolled back; a bad edit changed git gating for every lane with no
/// version trail; and "can't reproduce on the current file" could not tell an
/// already-fixed guard from one that changed under us (the exact ambiguity that
/// cost AMUX-3003 an hour, and that AF-27 lived through — three hypotheses died
/// before a fired watch found the root).
///
/// INVARIANT: the guard actually running is byte-identical to the source
/// committed at `scripts/git-hooks/git-shared-guard.py`, which install.sh
/// installs from. A drift means someone hand-edited the runtime copy — the
/// unreviewable, un-rollback-able state this card exists to make impossible —
/// and now it self-announces in /api/health/invariants instead of hiding until
/// the next incident that "can't reproduce".
///
/// `committed_src` is embedded in the binary at build time (`include_str!`), so
/// the server always carries the canonical version and CI rebuilds catch a
/// tampered committed copy too. Pure: it shas both sides, so a test drives it
/// with plain strings. Unreadable (e.g. a single-tenant container that never
/// installed the hook) is Unknown, not Fail — no environment branch, the check
/// simply reports it could not reach a verdict there.
///
/// GENERALISED for AMUX-2936 (2026-08-15). The report hook needed the identical
/// check, and "mirror it exactly, it is a near-copy" is precisely how a repo
/// acquires two implementations of one rule that must then be kept in step
/// forever (ethos D6). The rule does not differ between the two scripts — what
/// RUNS must equal what is COMMITTED — so only the nouns are parameters, and a
/// third installed script costs one const rather than one more copy.
pub struct InstalledScript {
    /// Kept STABLE across this refactor: consumers match on `invariant_id`, so
    /// renaming one would silently orphan whatever is keyed to it.
    pub id: &'static str,
    /// What the reader must go look at, e.g. `~/.amux/hook-report.sh`.
    pub runtime_path: &'static str,
    /// Repo-relative source `install.sh` copies from.
    pub committed_path: &'static str,
    /// Noun for the prose ("guard", "report hook").
    pub noun: &'static str,
}

/// AMUX-3033: the PreToolUse Bash hook that gates git in shared checkouts.
pub const GIT_SHARED_GUARD: InstalledScript = InstalledScript {
    id: "hooks.shared_guard_matches_committed",
    runtime_path: "~/.amux/hooks/git-shared-guard.py",
    committed_path: "scripts/git-hooks/git-shared-guard.py",
    noun: "guard",
};

/// AMUX-2936: the Stop / UserPromptSubmit / PostToolUse hook that reports each
/// lane's state, model and token count — the D1 control plane, and the sole
/// input to auto-compact (D5). It spent months as an UNVERSIONED runtime file
/// carrying a warning about its own forking, which is where that warning died.
pub const REPORT_HOOK: InstalledScript = InstalledScript {
    id: "hooks.report_hook_matches_committed",
    runtime_path: "~/.amux/hook-report.sh",
    committed_path: "scripts/hooks/hook-report.sh",
    noun: "report hook",
};

/// Large untargeted Read/Bash calls are routed to the configured helper model.
/// This is fleet-wide context/cost policy, so the script running outside the
/// checkout must remain byte-identical to the reviewable committed source.
pub const LARGE_READ_GUARD: InstalledScript = InstalledScript {
    id: "hooks.large_read_guard_matches_committed",
    runtime_path: "~/.amux/hooks/large-read-guard.py",
    committed_path: "scripts/hooks/large-read-guard.py",
    noun: "large-read router",
};

/// The boundary guard (payments, email, credentials, resources, the subagent
/// cap). Mac disk RCAs 20261025-190143, 20261026-140441 and 20261026-235522:
/// its fix letting the per-worker disk budget measure a big scratch
/// (f47ddbe29) sat uninstalled for two days. The installed guard kept timing
/// out on mxp-gs12's scratch, so the 100 GB budget never applied while that
/// scratch passed 800 GB and the disk filled, and /api/boundaries'
/// `guard_matches_build: false` was a field nobody's health page showed.
pub const BOUNDARY_GUARD: InstalledScript = InstalledScript {
    id: "hooks.boundary_guard_matches_committed",
    runtime_path: "~/.amux/hooks/boundary-guard.py",
    committed_path: "scripts/hooks/boundary-guard.py",
    noun: "boundary guard",
};

/// The read-only gate boundaries.toml's tenant-workload-gate names by its
/// installed path (`gate_command`). mixpeek-dev booted on 2026-11-24 with the
/// guard and registry updated and no gate (cloud/desktop/update.sh never copied
/// it), and this Mac had none either, so a worker told to run it found nothing.
/// Absence is a FAIL here, unlike the other installed scripts, because the
/// guard's own refusal points at this file.
pub const TENANT_GATE: InstalledScript = InstalledScript {
    id: "hooks.tenant_gate_installed",
    runtime_path: "~/.amux/hooks/tenant-gate.sh",
    committed_path: "scripts/tenant-gate.sh",
    noun: "tenant gate",
};

/// [`installed_script_matches_committed`] for the tenant gate, with a missing
/// or non-executable file failing loudly instead of reading Unknown.
/// `executable` is None when the mode could not be read.
pub fn tenant_gate_installed(
    baked_src: &str,
    head_src: Option<&str>,
    worktree_src: Option<&str>,
    runtime: Result<String, std::io::Error>,
    executable: Option<bool>,
) -> Vec<InvariantResult> {
    let spec = &TENANT_GATE;
    let remedy = format!(
        "install it from a checkout at origin/main: install -m 755 {} {} (./install.sh and \
         cloud/desktop/update.sh both do this)",
        spec.committed_path, spec.runtime_path
    );
    match runtime {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            vec![InvariantResult::fail(
                spec.id,
                format!("{} installed at {}", spec.noun, spec.runtime_path),
                format!(
                    "no {} at {}: the tenant-workload-gate refusal tells workers to run it there and \
                     they find nothing. {remedy}",
                    spec.noun, spec.runtime_path
                ),
            )
            .evidence(json!({"runtime_path": spec.runtime_path, "committed_path": spec.committed_path, "missing": true}))]
        }
        Err(e) => installed_script_matches_committed(spec, baked_src, head_src, worktree_src, Err(e.to_string())),
        Ok(text) => {
            if executable == Some(false) {
                return vec![InvariantResult::fail(
                    spec.id,
                    format!("{} at {} is executable", spec.noun, spec.runtime_path),
                    format!("{} at {} is not executable, so running it by path fails. {remedy}", spec.noun, spec.runtime_path),
                )
                .evidence(json!({"runtime_path": spec.runtime_path, "executable": false}))];
            }
            installed_script_matches_committed(spec, baked_src, head_src, worktree_src, Ok(text))
        }
    }
}

/// The push gate every land goes through (AF-1129). A landed change to it
/// reached no real push until a manual install, so the script-tests leg ran only
/// in fixtures. The builder syncs it now; this says when that stops working.
pub const PRE_PUSH_HOOK: InstalledScript = InstalledScript {
    id: "hooks.pre_push_matches_committed",
    runtime_path: ".git/hooks/pre-push",
    committed_path: "scripts/git-hooks/pre-push",
    noun: "pre-push hook",
};

/// `git.shared_config_is_not_bare` (AF-1116): the shared checkout's own
/// .git/config carries no `core.bare=true` and no `core.worktree`. Either one
/// makes every lane's git in the main checkout read the wrong tree. On
/// 2026-10-31 core.bare=true appeared at 20:17Z with no writer in any log and
/// was noticed only when a land refused a minute later; this says so on the
/// next evaluation instead. `config` is the file's text; None when unread.
pub fn shared_config_is_not_bare(path: &str, config: Option<&str>) -> InvariantResult {
    const ID: &str = "git.shared_config_is_not_bare";
    let Some(text) = config else {
        return InvariantResult::unknown(ID, format!("could not read {path}"));
    };
    let mut in_core = false;
    let (mut bare, mut worktree) = (None::<String>, None::<String>);
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_core = t.trim_start_matches('[').trim_end_matches(']').trim().eq_ignore_ascii_case("core");
            continue;
        }
        if !in_core {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').to_string());
            if k == "bare" { bare = Some(v.to_ascii_lowercase()); }
            if k == "worktree" { worktree = Some(v); }
        }
    }
    let is_bare = bare.as_deref() == Some("true");
    if !is_bare && worktree.is_none() {
        return InvariantResult::pass(ID).evidence(json!({"config": path, "core_bare": bare, "measured": true, "n_considered": 1}));
    }
    let mut fix = Vec::new();
    if worktree.is_some() { fix.push(format!("git config --file {path} --unset core.worktree")); }
    if is_bare { fix.push(format!("git config --file {path} core.bare false")); }
    InvariantResult::fail(
        ID,
        "the shared checkout's .git/config sets neither core.bare=true nor core.worktree",
        format!("{path} sets {}{}: every lane's git in the main checkout reads that as its tree. Fix: {}",
            if is_bare { "core.bare=true " } else { "" },
            worktree.as_deref().map(|w| format!("core.worktree={w}")).unwrap_or_default(),
            fix.join(" && ")),
    )
    .evidence(json!({"config": path, "core_bare": bare, "core_worktree": worktree, "fix": fix, "measured": true, "n_considered": 1}))
}

/// The worktree copy, only when it is an edit: different from the checkout's
/// own HEAD. `None` when it equals HEAD, so a clean but lagging checkout reads
/// as a stale install rather than as an uncommitted edit (AF-1160).
pub fn uncommitted_edit(on_disk: String, local_head: Option<&str>) -> Option<String> {
    (local_head != Some(on_disk.as_str())).then_some(on_disk)
}

/// AF-132: the committed side must be read at CHECK time, not baked at build
/// time. These scripts are not compiled into the binary's deploy unit — the
/// builder rebuilds only on crates//Cargo.* commits — so a script-only commit
/// (4f06e22) left the baked sha stale and this check fired on the HEALTHY
/// state, calling "runtime == HEAD, tree clean" an unreviewed hand-edit and
/// prescribing a remedy (reinstall from source) that produces the
/// byte-identical file already running. A loud wrong probe with an unwalkable
/// remedy is the AMUX-2140 shape: the sanctioned instruction and the failure
/// are the same action.
///
/// `head_src` is `git show HEAD:<path>` at check time (None when no repo is
/// reachable — the cloud image); `worktree_src` is the tracked source file as
/// it sits on disk. The verdict table, in order:
/// - runtime == HEAD                          -> PASS (the healthy state).
/// - runtime == worktree != HEAD              -> fail: an UNCOMMITTED edit is
///   installed — real, actionable, and a different claim from a hand-edit.
/// - runtime != both                          -> the original hand-edit alarm,
///   now true when it fires.
/// - no git (head_src None): fall back to the build-time baked source, and a
///   mismatch HEDGES — it names both possible causes and this binary's own
///   commit (its receipt's), because from a baked sha alone a hand-edit
///   and a binary predating a legitimate script commit are indistinguishable.
pub fn installed_script_matches_committed(
    spec: &InstalledScript,
    baked_src: &str,
    head_src: Option<&str>,
    worktree_src: Option<&str>,
    runtime: Result<String, String>,
) -> Vec<InvariantResult> {
    let id = spec.id;
    let content = match runtime {
        Err(e) => {
            return vec![InvariantResult::unknown(
                id,
                format!(
                    "runtime {} {} unreadable: {e}",
                    spec.noun, spec.runtime_path
                ),
            )]
        }
        Ok(c) => c,
    };
    let runtime_sha = sha256_hex(content.as_bytes());
    if let Some(head) = head_src {
        let head_sha = sha256_hex(head.as_bytes());
        if runtime_sha == head_sha {
            return vec![InvariantResult::pass(id)];
        }
        let wt_matches = worktree_src
            .map(|w| sha256_hex(w.as_bytes()) == runtime_sha)
            .unwrap_or(false);
        let observed = if wt_matches {
            format!(
                "runtime {} matches an UNCOMMITTED edit of {} (runtime == worktree, sha {}, \
                 the committed copy (origin/main, else HEAD) has {}) — commit the tracked source; the installed copy already \
                 carries the edit.",
                spec.noun,
                spec.committed_path,
                &runtime_sha[..12],
                &head_sha[..12],
            )
        } else {
            format!(
                "runtime {} sha {} DRIFTED from {} as committed (origin/main, else HEAD: {}) and matches the worktree \
                 copy of neither: an older install that missed later fixes, or an unreviewed \
                 hand-edit. Reinstall from source (./install.sh, or scripts/install-hooks.sh \
                 for the hooks alone) or fold the edit back into the committed copy.",
                spec.noun,
                &runtime_sha[..12],
                spec.committed_path,
                &head_sha[..12],
            )
        };
        return vec![InvariantResult::fail(
            id,
            format!("runtime {} == committed sha {}", spec.noun, &head_sha[..12]),
            observed,
        )
        .evidence(json!({
            "committed_sha": head_sha,
            "runtime_sha": runtime_sha,
            "runtime_matches_worktree": wt_matches,
            "committed_source": "origin/main, else HEAD (read at check time)",
            "runtime_path": spec.runtime_path,
            "committed_path": spec.committed_path,
        }))];
    }
    // No repo reachable: baked fallback, hedged on mismatch.
    let baked_sha = sha256_hex(baked_src.as_bytes());
    if runtime_sha == baked_sha {
        return vec![InvariantResult::pass(id)];
    }
    vec![InvariantResult::fail(
        id,
        format!("runtime {} == baked sha {}", spec.noun, &baked_sha[..12]),
        format!(
            "runtime {} sha {} differs from the source baked into this binary (built at \
             commit {}) and no repo is reachable to read HEAD — EITHER a hand-edit of the \
             runtime copy OR this binary predates a legitimate commit of {} (script-only \
             commits do not trigger a rebuild). Confirm against /health's commit before \
             acting; reinstalling only helps in the first case.",
            spec.noun,
            &runtime_sha[..12],
            crate::activation::served().short,
            spec.committed_path,
        ),
    )
    .evidence(json!({
        "committed_sha": baked_sha,
        "runtime_sha": runtime_sha,
        "committed_source": "baked at build time (no repo reachable)",
        "build_commit": crate::activation::served().short,
        "runtime_path": spec.runtime_path,
        "committed_path": spec.committed_path,
    }))]
}

// ---------------------------------------------------------------------------
// 6b2. Are auto-filed cards DISPATCHABLE? (AF-137)
// ---------------------------------------------------------------------------

/// AF-137: 215 auto-filed cards sat in todo with session=NULL while
/// auto-pickup's predicate is `i.session=?1` — every card the autofix files
/// was structurally invisible to the mechanism that hands cards to lanes,
/// and BOTH halves reported success (the filer filed, the pickup found
/// nothing to do). AMUX-2872 said "this card is the only place it shows up"
/// and then sat unseen for 11 days while the nightly failed 13 of 13 runs.
/// Rule 1 in its exact shape: who receives this, by default? Nobody — and
/// rule 4's: the gap left no trace anywhere anyone looks. This check IS that
/// trace. The remedy it names is real: AMUX_AUTOFIX_SESSION routes new
/// filings; the backlog needs the recovery sweep, not a 215-card discharge
/// into one lane's queue (the migration-event shape rule 1 warns about).
pub fn autofix_cards_are_dispatchable(
    open_unowned: i64,
    examples: &[String],
) -> Vec<InvariantResult> {
    const ID: &str = "board.autofix_cards_are_dispatchable";
    if open_unowned <= 0 {
        return vec![InvariantResult::pass(ID)];
    }
    vec![InvariantResult::fail(
        ID,
        "every open auto-filed card has a session, so auto-pickup can reach it".to_string(),
        format!(
            "{open_unowned} open auto-filed card(s) have NO session — auto-pickup selects on              i.session=?1, so no lane will EVER be offered them; the detector that filed them              is writing reports nobody receives (e.g. {}). New filings: set              AMUX_AUTOFIX_SESSION in server.env. Backlog: run the recovery sweep (close              reports whose subject has recovered, route the live ones) — do NOT bulk-assign              the backlog into one queue.",
            examples.join(", "),
        ),
    )
    .evidence(json!({"open_unowned": open_unowned, "examples": examples}))]
}

/// Managed todo queues must belong to registered workers. Isolated workers
/// are raw CLI transport and excluded by the caller, regardless of liveness.
pub fn todo_is_reachable_by_dispatch(
    stranded: &[(String, i64)],
    total_live_todo: i64,
) -> Vec<InvariantResult> {
    const ID: &str = "board.todo_is_reachable_by_dispatch";
    let n: i64 = stranded.iter().map(|(_, c)| *c).sum();
    if n <= 0 {
        return vec![InvariantResult::pass(ID).evidence(json!({
            "stranded": 0,
            "total_live_todo": total_live_todo,
        }))];
    }
    let pct = if total_live_todo > 0 {
        n * 100 / total_live_todo
    } else {
        0
    };
    let who: Vec<String> = stranded
        .iter()
        .map(|(lane, c)| format!("{lane} ({c})"))
        .collect();
    vec![InvariantResult::fail(
        ID,
        "every managed todo card belongs to a registered worker"
            .to_string(),
        format!(
            "{n} of {total_live_todo} managed todo card(s) ({pct}%) belong to unregistered workers: {}. Restore the worker, reassign the task to its intended managed worker, or move it to backlog. Do NOT bulk-assign unrelated work into one queue.",
            who.join(", "),
        ),
    )
    .evidence(json!({
        "stranded": n,
        "total_live_todo": total_live_todo,
        "pct_of_live_todo": pct,
        "by_lane": stranded.iter().map(|(l, c)| json!({"lane": l, "todo": c})).collect::<Vec<_>>(),
    }))
    // The stranded count is the size of this fault: a card discarded at 1
    // stranded card does not speak for 49 (AF-1045).
    .magnitude(n)]
}

/// A credential-shaped `NAME=VALUE` seen in a live process argument list.
///
/// THE VALUE IS NEVER CARRIED, here or anywhere downstream. Only its length,
/// which distinguishes a real key from the empty `ANTHROPIC_API_KEY=` an OAuth
/// worker uses to suppress an inherited one, and which cannot itself be a key.
/// A detector for leaked secrets that logs the secret is the leak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgvSecret {
    pub pid: String,
    pub key: String,
    pub value_len: usize,
    /// How long the carrying process has been alive, when `ps` could say.
    ///
    /// AMUX-4985: without this, a 3d22h exposure in a long-lived tmux server
    /// and a 90-second agent shell command are the same verdict. They are not
    /// the same risk, and the difference decides whether a firing is an
    /// incident or a habit worth changing. AMUX-4946's original harm was
    /// measured at 3d22h precisely because the carrier outlived everything.
    pub age_s: Option<u64>,
    /// The carrier's executable name and its parent pid (AMUX-6586). The
    /// verdict kept only a pid, and the carriers are often seconds old, so
    /// 8 credentials in one 5 s process (2026-10-29 13:40Z) could not be
    /// traced to whatever launched it. Names only; never an argument.
    pub exe: String,
    pub ppid: String,
    /// The first words of the carrier's command line, each credential masked
    /// (AF/AMUX-6586). `exe` alone said "bash under pid 1" for a detached
    /// carrier, which names no script. See [`argv_command_head`].
    pub cmd_head: String,
}

/// The first [`CMD_HEAD_WORDS`] words of a command line, each capped at 40
/// characters, with every `NAME=VALUE` word whose NAME is env-shaped reduced
/// to `NAME=<len N>`. Short on purpose: the scanner only recognises
/// `NAME=VALUE`, so a longer excerpt could carry a secret in another form
/// (`--password x`); five short words name a script without that risk.
pub const CMD_HEAD_WORDS: usize = 5;

pub fn argv_command_head(command: &str) -> String {
    command
        .split_whitespace()
        .take(CMD_HEAD_WORDS)
        .map(|w| match w.split_once('=') {
            Some((k, v)) if argv_key_is_env_shaped(k.trim_start_matches(['\'', '"'])) => {
                format!("{}=<len {}>", k, v.len())
            }
            _ => w.chars().take(40).collect(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Is this argv value a shell expansion rather than a value? (AMUX-6586)
///
/// `ssh host 'PLANE_KEY=$(cat plane.key) cmd'` puts the text `$(cat` in the
/// local argv; the remote shell expands it, so no secret is here. Split on
/// whitespace, such a value starts with `$` or a backtick. It flagged 104 of
/// the 171 failures on 2026-10-29 as two "credentials" of length 5 and 6.
///
/// Or CODE (2026-10-31): the land gate's review runs `claude -p <prompt>`, and
/// a prompt carrying a diff with `DOOR_SECRET=os.path.join(etc, "secret")` put
/// `DOOR_SECRET=os.path.join(etc,` (len 17) in argv, three processes at once.
/// A credential is base64, hex or a dashed token; it never holds a bracket, a
/// comma or a quote, and source text nearly always does.
pub fn argv_value_is_expansion(value: &str) -> bool {
    value.starts_with('$') || value.starts_with('`') || value.contains(['(', ')', ',', '"', '\''])
}

/// Does this argv key have the SHAPE of an environment variable? (AMUX-4964)
///
/// The spawn guard `env_pair_is_argv_safe` is deliberately case-INSENSITIVE,
/// and correctly so: it decides what amux itself is allowed to create, where a
/// lowercase `openai_api_key` is an evasion rather than a coincidence. Its own
/// test says "case is not a defence".
///
/// Reading the WHOLE process table is a different problem, and reusing that
/// predicate there was my mistake. It filed within hours on
/// `jsonwebtoken (len 86)` — the npm JWT library, whose name uppercases to
/// contain TOKEN. Nothing was leaked; a package name was read as a credential.
///
/// So the scanner additionally requires the key to look like an env var:
/// no lowercase. Credentials on this box are UPPER_SNAKE without exception,
/// and the guard above still refuses a lowercase spelling at the point of
/// creation, so the layer that can be evaded is not the layer that matters.
/// A security invariant that cries wolf is one people learn to skip past,
/// which is worse than not having it.
pub fn argv_key_is_env_shaped(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// AMUX-4946: is any live process carrying a credential in its argv?
///
/// Process arguments are world-readable, and a tmux SERVER keeps the argv of
/// the `new-session` that created it for its whole lifetime — measured at
/// 3d22h with a live `OPENAI_API_KEY` in it, readable by every lane, script
/// and diagnostic on a box running ~60 of them.
///
/// AMUX-4803 fixed the path that caused it, and this watches for the CONDITION
/// instead. That difference is the point: the spawn guard is a source test
/// scoped to one block plus a predicate on one backend, so a leak arriving
/// from any other path — a new spawn site, a script, a hook — would be as
/// invisible as the original was. The original was found by reading `ps`, not
/// by a failing test, and its own guard says so. This is that read, on a tick.
pub fn no_secrets_in_process_argv(
    found: &[ArgvSecret],
    n_considered: usize,
) -> Vec<InvariantResult> {
    const ID: &str = "security.no_secrets_in_process_argv";
    if found.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(json!({
            "processes_with_secrets": 0,
            "n_considered": n_considered,
            "measured": true,
        }))];
    }
    let mut pids: Vec<&str> = found.iter().map(|f| f.pid.as_str()).collect();
    pids.sort_unstable();
    pids.dedup();
    let who: Vec<String> = found
        .iter()
        .map(|f| {
            let what = if f.exe.is_empty() { String::new() } else { format!(", {} under pid {}", f.exe, f.ppid) };
            let what = if f.cmd_head.is_empty() { what } else { format!("{what}, `{}`", f.cmd_head) };
            match f.age_s {
                Some(a) => format!("pid {} {} (len {}, alive {}s{what})", f.pid, f.key, f.value_len, a),
                None => format!("pid {} {} (len {}, age unknown{what})", f.pid, f.key, f.value_len),
            }
        })
        .collect();
    vec![InvariantResult::fail(
        ID,
        "no live process carries a credential-shaped NAME=VALUE in its argv".to_string(),
        format!(
            "{} credential-shaped value(s) in the argv of {} process(es), readable by every \
             process on this box: {}. Names and lengths only; the values are deliberately not \
             read into this verdict. Pass secrets with `tmux set-environment` after the session \
             exists, never as `-e KEY=VALUE` (AMUX-4803/AMUX-4946).",
            found.len(),
            pids.len(),
            who.join(", "),
        ),
    )
    .evidence(json!({
        "processes_with_secrets": pids.len(),
        "pairs": found.len(),
        "n_considered": n_considered,
        "measured": true,
        "keys": found.iter().map(|f| json!({
            "pid": f.pid, "key": f.key, "value_len": f.value_len, "age_s": f.age_s,
            "exe": f.exe, "ppid": f.ppid, "cmd_head": f.cmd_head}))
            .collect::<Vec<_>>(),
        "max_age_s": found.iter().filter_map(|f| f.age_s).max(),
    }))]
}

/// A shell schedule whose OWNER can no longer read what it produces.
#[derive(Debug, Clone)]
pub struct OrphanedShellSchedule {
    pub schedule_id: String,
    pub title: String,
    pub owner: String,
    pub cause: String,
    pub failed_24h: i64,
    pub runs_24h: i64,
}

/// `schedule.shell_owner_can_read`: a shell schedule needs no lane to deliver
/// into, so `schedule.target_can_receive` skips it, but its owner is still who
/// reads its failures. On 2026-10-04 the MVS production canary (0 of 50 writes
/// in 16 of 24 runs), the restore canary ("LOSS RISK", 21 of 24) and the spend
/// actuator (failing every run for 3 days) all belonged to archived workers, so
/// every failure reached nobody. An owner that is unset is counted, not failed.
pub fn shell_schedule_owners_can_read(
    rows: &[OrphanedShellSchedule],
    total_shell: i64,
    unowned: i64,
) -> Vec<InvariantResult> {
    const ID: &str = "schedule.shell_owner_can_read";
    if rows.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(json!({
            "orphaned": 0, "total_enabled_shell": total_shell, "unowned": unowned,
            "measured": true, "n_considered": total_shell,
        }))];
    }
    let mut sorted: Vec<&OrphanedShellSchedule> = rows.iter().collect();
    sorted.sort_by(|a, b| b.failed_24h.cmp(&a.failed_24h).then_with(|| a.schedule_id.cmp(&b.schedule_id)));
    let names = sorted
        .iter()
        .map(|r| format!("{} '{}' -> owner '{}' is {} ({} of {} runs failed in 24h)", r.schedule_id, r.title, r.owner, r.cause, r.failed_24h, r.runs_24h))
        .collect::<Vec<_>>()
        .join("; ");
    vec![InvariantResult::fail(
        ID,
        "every enabled shell schedule is owned by a worker that can read its results".to_string(),
        format!(
            "{} of {total_shell} enabled shell schedule(s) belong to an owner that can never read them, so their failures reach nobody: {names}. Reassign each to a live worker (PATCH /api/schedules/<id> {{\"session\": \"<worker>\"}}) or disable it.",
            rows.len()
        ),
    )
    .evidence(json!({
        "orphaned": sorted.iter().map(|r| json!({"schedule_id": r.schedule_id, "title": r.title, "owner": r.owner, "cause": r.cause, "failed_24h": r.failed_24h, "runs_24h": r.runs_24h})).collect::<Vec<_>>(),
        "total_enabled_shell": total_shell, "unowned": unowned,
        "measured": true, "n_considered": total_shell,
    }))]
}

#[cfg(test)]
mod shell_owner_tests {
    use super::*;
    fn row(id: &str, failed: i64) -> OrphanedShellSchedule {
        OrphanedShellSchedule { schedule_id: id.into(), title: "t".into(), owner: "gone".into(), cause: "archived".into(), failed_24h: failed, runs_24h: 24 }
    }
    #[test]
    fn no_orphans_pass_with_their_population() {
        let r = shell_schedule_owners_can_read(&[], 40, 3);
        assert_eq!(r[0].status, crate::invariants::Status::Pass);
        assert_eq!(r[0].evidence["total_enabled_shell"], 40);
    }
    #[test]
    fn an_archived_owner_fails_and_is_named_worst_first() {
        let r = shell_schedule_owners_can_read(&[row("SCHED-1", 2), row("SCHED-2", 24)], 40, 0);
        assert_eq!(r[0].status, crate::invariants::Status::Fail);
        let obs = r[0].observed.clone();
        assert!(obs.find("SCHED-2").unwrap() < obs.find("SCHED-1").unwrap(), "{obs}");
        assert!(obs.contains("owner 'gone' is archived (24 of 24 runs failed in 24h)"), "{obs}");
    }
}

/// One enabled schedule whose target cannot receive it (AMUX-4784).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndeliverableSchedule {
    pub schedule_id: String,
    pub title: String,
    pub target: String,
    /// Slug from `TargetRefusal::cause()`, so the check groups on the same
    /// vocabulary the deliverer refuses with.
    pub cause: String,
    /// Consecutive refusals already recorded for this schedule. Evidence of
    /// how long it has been firing into nothing, not part of the predicate.
    pub refusals: i64,
    /// Whether the target has any future in which it receives without someone
    /// editing the SCHEDULE. Archived has none; paused and isolated do.
    pub terminal: bool,
}

/// An enabled schedule claims it will fire. One pointed at a lane that cannot
/// receive it makes a claim nothing can honour.
///
/// THE PRECEDENT IS `board.todo_is_reachable_by_dispatch`, directly above, and
/// the reasoning transfers exactly: "`todo` is the dispatch queue — a card here
/// claims to be next" and nothing will ever offer it. This is the same shape
/// for schedules, and it existed for cards while 37 of 76 enabled schedules
/// refused on every tick, some for seven weeks, with no check reading
/// `last_delivery` or `last_refusal_reason` at all.
///
/// SHELL SCHEDULES ARE EXEMPT, and the exemption is named rather than silent
/// (ethos rule 1): `kind='shell'` runs a command with no lane to deliver into
/// (scheduler.rs `run_shell`), so it has no target that could be archived.
///
/// TERMINAL AND TEMPORARY ARE REPORTED SEPARATELY because they are different
/// decisions. An ARCHIVED target has no state in which it ever delivers, so its
/// schedules can be disabled or repointed without guessing at intent. PAUSED and
/// ISOLATED are ordinary temporary states, and those schedules are RIGHT to keep
/// their cadence; folding them together would push someone toward disabling a
/// schedule whose lane resumes tomorrow.
pub fn schedule_targets_can_receive(
    rows: &[UndeliverableSchedule],
    total_enabled: i64,
) -> Vec<InvariantResult> {
    const ID: &str = "schedule.target_can_receive";
    if rows.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(json!({
            "undeliverable": 0,
            "total_enabled": total_enabled,
        }))];
    }
    let mut sorted: Vec<&UndeliverableSchedule> = rows.iter().collect();
    // Worst first, and "worst" is how long it has been firing into nothing.
    sorted.sort_by(|a, b| {
        b.terminal
            .cmp(&a.terminal)
            .then_with(|| b.refusals.cmp(&a.refusals))
            .then_with(|| a.schedule_id.cmp(&b.schedule_id))
    });
    let terminal: Vec<&&UndeliverableSchedule> = sorted.iter().filter(|r| r.terminal).collect();
    let temporary: Vec<&&UndeliverableSchedule> = sorted.iter().filter(|r| !r.terminal).collect();
    let pct = if total_enabled > 0 {
        rows.len() as i64 * 100 / total_enabled
    } else {
        0
    };
    let name = |r: &&&UndeliverableSchedule| {
        format!(
            "{} -> '{}' is {} ({} refusal(s))",
            r.schedule_id, r.target, r.cause, r.refusals
        )
    };
    let row = |r: &&&UndeliverableSchedule| {
        json!({
            "schedule_id": r.schedule_id,
            "title": r.title,
            "target": r.target,
            "cause": r.cause,
            "refusals": r.refusals,
            "terminal": r.terminal,
        })
    };
    vec![InvariantResult::fail(
        ID,
        "every enabled schedule targets a lane that can actually receive it".to_string(),
        format!(
            "{} of {total_enabled} enabled schedule(s) ({pct}%) fire into a lane that refuses \
             them. {} have a target that can NEVER receive (archived, unregistered or unset), \
             so those are a decision someone can make now: {}. The other {} are targets that \
             are only temporarily unavailable (paused or isolated), and those schedules are \
             right to keep their cadence: {}. An enabled schedule claims it will fire; these \
             claims nothing can honour, and until this check existed nothing read \
             `last_delivery` or `last_refusal_reason`, so they went unseen for weeks.",
            rows.len(),
            terminal.len(),
            if terminal.is_empty() {
                "none".to_string()
            } else {
                terminal.iter().map(name).collect::<Vec<_>>().join("; ")
            },
            temporary.len(),
            if temporary.is_empty() {
                "none".to_string()
            } else {
                temporary.iter().map(name).collect::<Vec<_>>().join("; ")
            },
        ),
    )
    .evidence(json!({
        "undeliverable": rows.len(),
        "total_enabled": total_enabled,
        "pct_of_enabled": pct,
        "terminal_count": terminal.len(),
        "temporary_count": temporary.len(),
        "terminal": terminal.iter().map(row).collect::<Vec<_>>(),
        "temporary": temporary.iter().map(row).collect::<Vec<_>>(),
        "shell_exempt_note": "kind='shell' schedules are not counted: they run a command with \
                              no lane to deliver into, so they have no target to refuse.",
    }))]
}

/// One (lane, card) pair that crossed the repeat threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatOfferPair {
    pub lane: String,
    pub card: String,
    pub claims: i64,
    /// Whether the card has since reached a terminal status. A closed card
    /// cannot be re-offered again, so its repeats are history rather than a
    /// live fault.
    pub card_closed: bool,
}

/// Is a lane being handed the same card over and over? (AF-543)
///
/// The drain re-offers a card a lane has already declined, and until now nobody
/// could see it happening — a lane cannot tell "I have never seen this card"
/// from "I have re-parked it eleven times", and neither can anyone reading the
/// board. `backend` turned their drain OFF over this, and the thing they could
/// not see was a GROUP BY away the whole time.
///
/// THE HISTORY WAS NEVER MISSING, which is the part worth stating because the
/// originating card got it wrong. `task.claimed` events carry the issue id and
/// the session. `AMUX_RECLAIM_COOLDOWN_S` is their only consumer and reads them
/// as a RATE LIMIT — anything newer than the cut is excluded — which discards
/// the count. A cooldown asks "was this recently?"; the loop needs "how many
/// times?", and nothing asked.
///
/// THE THRESHOLD IS MEASURED, NOT PICKED. Over 7 days, 1027 (lane, card) pairs:
/// 867 claimed once, 104 twice, 39 three times, then 9 at four and a tail to 9x.
/// A second claim is ordinary — claim, park, reclaim. The distribution knees
/// between 3 and 4, and >= 4 is 17 pairs, 1.7%, which is small enough to act on
/// and large enough to be real.
///
/// It REPORTS and does not throttle. Whether a repeat should trigger backoff, a
/// defer marker, or a re-park refresh is an open decision (AF-514) that belongs
/// to the owner; publishing the number does not presuppose any of them, and it is
/// the number all three would need.
///
/// SPLITS RESOLVED FROM LIVE, because the raw count is dominated by history and
/// reads as an emergency that is not there (AMUX-4541). Measured on the live
/// board 2026-09-16: 40 pairs over threshold carrying 847 claims between them,
/// of which 23 pairs and 742 claims (88% of the claims) are on cards that have
/// since CLOSED. The headline said "worst 315x". That pair is desktop/DESKT-30,
/// a verified card whose last claim landed 55 minutes before its final update,
/// and the 7-day window kept re-reporting it for days afterwards. The worst
/// pair on a card anyone can still act on is 25x.
///
/// So a reader triaging this was pointed at the wrong end of the distribution.
/// The counts were all correct; the framing was not, which is the same defect
/// one level up from the one the check exists to report.
pub fn repeat_offers_are_visible(
    pairs: &[RepeatOfferPair],
    total_pairs: i64,
    threshold: i64,
) -> Vec<InvariantResult> {
    const ID: &str = "board.repeat_offers_are_visible";
    let (live, closed): (Vec<&RepeatOfferPair>, Vec<&RepeatOfferPair>) =
        pairs.iter().partition(|p| !p.card_closed);
    let row = |p: &&RepeatOfferPair| json!({"lane": p.lane, "card": p.card, "claims": p.claims});
    let closed_claims: i64 = closed.iter().map(|p| p.claims).sum();
    // BOTH HALVES IN THE EVIDENCE WHETHER IT PASSES OR FAILS. A reader has to be
    // able to tell "nothing is cycling" from "the cycling stopped when the cards
    // closed", and those are different facts about the fleet.
    let shared = json!({
        "threshold": threshold,
        "pairs_considered": total_pairs,
        "over_threshold_live": live.len(),
        "over_threshold_closed": closed.len(),
        "closed_claims": closed_claims,
        "closed_note": "these pairs crossed the threshold on cards that have SINCE CLOSED. A \
                        closed card cannot be re-offered, so they are history inside the window, \
                        not a live fault. They dominate the raw count.",
        "live": live.iter().take(10).map(row).collect::<Vec<_>>(),
        "closed": closed.iter().take(10).map(row).collect::<Vec<_>>(),
    });
    if live.is_empty() {
        // The population, beside the zero: "no lane is being cycled" and "no
        // claim events were readable" are different facts (ethos rule 4).
        return vec![InvariantResult::pass(ID).evidence(shared)];
    }
    let worst = live.iter().map(|p| p.claims).max().unwrap_or(0);
    let named: Vec<String> = live
        .iter()
        .take(5)
        .map(|p| format!("{}/{} {}x", p.lane, p.card, p.claims))
        .collect();
    vec![InvariantResult::fail(
        ID,
        "no lane is being re-offered the same card past the threshold".to_string(),
        format!(
            "{} (lane, card) pair(s) of {total_pairs} were claimed {threshold}+ times in the \
             window ON A CARD THAT IS STILL LIVE, worst {worst}x: {}. A further {} pair(s) \
             carrying {closed_claims} claim(s) crossed the threshold on cards that have since \
             closed and are in evidence.closed, because a closed card cannot be re-offered. The \
             drain is serving a card its lane has already declined, and the cooldown cannot see \
             it because it reads task.claimed as a rate limit rather than a count. This REPORTS \
             only; what a repeat should mean is AF-514's open decision.",
            live.len(),
            named.join(", "),
            closed.len(),
        ),
    )
    .evidence(shared)]
}

/// A card claiming to be live work, hidden from everything that could act (AF-544).
///
/// `amux board archive` promises to "hide a card from every view AND every
/// autonomy loop", which is right for a TERMINAL card. Applied to a `todo` or
/// `doing` card it produces a state with no honest reading: the status says the
/// work is live, and nothing — no view, no drain, no nudge, no human — will ever
/// surface it again. There is no signal anywhere that it happened.
///
/// THE MECHANISM, reported by studio-plg and verified in source:
/// `session_verbs::archive_session_issues` is
/// `UPDATE issues SET archived=?1 WHERE session=?3 AND deleted IS NULL AND
/// archived!=?1` — no status filter. Archiving a SESSION takes its todo, doing,
/// review, needsyou, backlog and blocked cards with it. `board::clear_done`
/// scopes correctly to `status='done'` and is not the cause; they checked and
/// ruled it out.
///
/// MEASURED 2026-09-06: 823 fleet-wide — 314 backlog, 273 todo, 107 needsyou,
/// 48 review, 43 doing, 38 blocked. studio-plg found the review slice; the whole
/// population is seventeen times it. One of theirs, SP-457, said "routing to the
/// server/backend lane" in its own description on 2026-08-01 and dispatched to
/// nobody for five weeks.
///
/// WHY THIS REPORTS RATHER THAN UN-ARCHIVING, and it is not reflex: the obvious
/// fix — make archive skip non-terminal statuses — leaves `todo` cards owned by
/// a lane that no longer exists, which `board_drive` cannot dispatch to. That is
/// exactly the stranded-card defect `todo_is_reachable_by_dispatch` reports one
/// card over. The naive fix trades this defect for that one, so the shape of the
/// remedy is a real decision and it is not this check's to make.
pub fn archived_cards_are_terminal(
    by_status: &[(String, i64)],
    worst_lane: Option<(String, i64)>,
) -> Vec<InvariantResult> {
    const ID: &str = "board.archived_cards_are_terminal";
    let total: i64 = by_status.iter().map(|(_, n)| *n).sum();
    if total == 0 {
        return vec![InvariantResult::pass(ID)
            .evidence(json!({"archived_non_terminal": 0, "by_status": []}))];
    }
    let breakdown: Vec<String> = by_status
        .iter()
        .map(|(st, n)| format!("{n} {st}"))
        .collect();
    let who = worst_lane
        .as_ref()
        .map(|(l, n)| format!(" Worst lane: {l} ({n}).", l = l, n = n))
        .unwrap_or_default();
    vec![InvariantResult::fail(
        ID,
        "an archived card is terminal — nothing archived still claims to be live work"
            .to_string(),
        format!(
            "{total} archived card(s) are in a NON-TERMINAL status ({}), so their status              says the work is live while no view, no drain, no nudge and no human will              ever surface them.{who} Archiving a SESSION does this:              archive_session_issues has no status filter. Do NOT bulk-unarchive — a todo              card owned by an archived lane is undispatchable (see              board.todo_is_reachable_by_dispatch); the shape of the remedy is a decision.",
            breakdown.join(", "),
        ),
    )
    .evidence(json!({
        "archived_non_terminal": total,
        "by_status": by_status.iter().map(|(s, n)| json!({"status": s, "count": n}))
            .collect::<Vec<_>>(),
        "worst_lane": worst_lane.map(|(l, n)| json!({"lane": l, "count": n})),
    }))]
}

/// Every open card's type is IN THE VOCABULARY (AMUX-3552).
///
/// An unknown type is not inert: `core_item_type` maps anything it does not
/// recognise to `Code`, the STRICTEST gate. So a card typed `bug` silently
/// demands "Implemented and merged" and "Tests / lint pass", and its owner —
/// who believes they set something meaningful — has only a false ack, `force`,
/// or rot as exits. That is ethos rule 3 arriving without anybody choosing it.
///
/// WHY THIS EXISTS AS A CHECK RATHER THAN A FIX. Both write paths already
/// validate: `POST /api/board` and `PATCH .../type` each return 400 with the
/// vocabulary and the reason. I assumed CREATE was the hole and TESTED it — it
/// refuses. The 14 live offenders (`bug` x12, `decision`, `docs`, across eight
/// lanes) were all created between 2026-07-30 and 2026-08-08, and validation
/// landed 2026-08-09 in b538866. They are PRE-VALIDATION RESIDUE, and zero have
/// been created since.
///
/// Which makes the real defect a migration one, and the reason it needs a
/// standing check rather than a one-off cleanup: validation started refusing new
/// bad writes and said nothing about the rows already holding bad values. They
/// sat for two weeks in the strictest gate with nothing pointing at them. Any
/// future addition to `KNOWN_TYPES` has exactly the same shape.
///
/// It reads `KNOWN_TYPES` rather than restating the list, so a type added there
/// cannot make this check wrong — the two-spellings problem that `KNOWN_TYPES`
/// own doc already flags against `ItemType::ALL`.
///
/// It does NOT propose a bulk retype. The 14 belong to eight other lanes and
/// reclassifying someone else's work is ethos rule 8; the message names them so
/// their owners can decide.
pub fn card_types_are_in_vocabulary(offenders: &[(String, String)]) -> Vec<InvariantResult> {
    const ID: &str = "board.card_types_are_in_vocabulary";
    if offenders.is_empty() {
        return vec![InvariantResult::pass(ID)];
    }
    let shown: Vec<String> = offenders
        .iter()
        .take(5)
        .map(|(id, t)| format!("{id}({t})"))
        .collect();
    vec![InvariantResult::fail(
        ID,
        "every open card's type is one of the known types, so its gate is the one its          owner chose"
            .to_string(),
        format!(
            "{} open card(s) carry a type outside the vocabulary ({}). An unknown type              falls through to the STRICTEST (code) gate, so these demand a merge their              owners never claimed and cannot exit honestly. Known types: {}. Do NOT bulk              retype — they belong to other lanes; surface each to its owner (AMUX-3552).",
            offenders.len(),
            shown.join(", "),
            crate::db::board_store::KNOWN_TYPES.join(" | "),
        ),
    )
    .evidence(json!({
        "count": offenders.len(),
        "offenders": offenders.iter().map(|(i, t)| json!({"id": i, "type": t})).collect::<Vec<_>>(),
        "known_types": crate::db::board_store::KNOWN_TYPES,
    }))]
}

// ---------------------------------------------------------------------------
// 10. Host memory + kernel-panic tripwire (AMUX-3397)
// ---------------------------------------------------------------------------

/// INCIDENT (AMUX-3396, 2026-08-19): the host kernel panicked on memory/swap
/// exhaustion at 14:03 and the entire 45-lane fleet died at once. Nothing in
/// amux recorded pressure before, the death during, or the cause after —
/// "why did every lane vanish" was answered by a human reading
/// /Library/Logs/DiagnosticReports by hand.
///
/// The verdict here is the KERNEL's, not a tuned amux threshold: level 4
/// (critical) means jetsam is imminent. Level 2 (warn) stays a pass — this
/// box visits warn routinely under normal load, and a flapping incident
/// teaches everyone to ignore it — but the level and swap numbers ride in
/// the evidence of every evaluation, and /health carries them continuously.
pub fn host_memory_not_critical(
    pressure_level: Option<u32>,
    swap_used_mb: Option<f64>,
    swap_total_mb: Option<f64>,
) -> Vec<InvariantResult> {
    const ID: &str = "host.memory_not_critical";
    let ev = json!({
        "pressure_level": pressure_level,
        "swap_used_mb": swap_used_mb,
        "swap_total_mb": swap_total_mb,
    });
    match pressure_level {
        Some(4) => vec![InvariantResult::fail(
            ID,
            "kernel memory pressure below critical".to_string(),
            format!(
                "kern.memorystatus_vm_pressure_level = 4 (CRITICAL), swap {:.0}/{:.0}MB — \
                 the state that preceded the 08-19 fleet-killing panic (AMUX-3396). Jetsam \
                 is imminent: shed lanes or memory before the kernel does it for you.",
                swap_used_mb.unwrap_or(0.0),
                swap_total_mb.unwrap_or(0.0),
            ),
        )
        .evidence(ev)],
        Some(_) => vec![InvariantResult::pass(ID).evidence(ev)],
        None => vec![InvariantResult::unknown(
            ID,
            "pressure level unmeasurable on this platform (no kern.memorystatus_vm_pressure_level)",
        )
        .evidence(ev)],
    }
}

/// AF-1683 (#505): macOS's fseventsd held a 74 GB footprint (65 GB of it
/// compressed or swapped) for four days while swap sat at 97%, and nothing in
/// amux named it. One failing result per non-worker process that has held at
/// least `hog_share` of RAM by footprint for `hog_secs`, keyed by name and
/// pid; an explicit pass for each one that cleared, so its incident heals
/// when the process exits or shrinks instead of waiting out the absent-entity
/// hour. A worker is never a hog here: shedding a worker's load is the
/// resources boundary's job. Unknown until a footprint sample exists.
/// One program a `com.amux.*` launchd job runs, compared with origin/main.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LaunchdProgram {
    pub job: String,
    pub path: String,
    /// `matches`, `stale` (differs, and its checkout has been behind main for
    /// over an hour), `catching_up` (differs, checkout behind for under an
    /// hour), `outside_repo` or `unreadable`.
    pub verdict: String,
    pub behind_s: Option<i64>,
}

/// AF-1826: a launchd job runs a script from a checkout, and a checkout that
/// is not origin/main runs old code forever. Measured 12-12:
/// com.amux.amuxhelper-poll ran the shared checkout's amuxhelper-poll.sh (1891
/// commits behind), which pulled the whole board every 5 minutes, ~73 GB a day,
/// six weeks after main's copy stopped (5f2fa607b).
pub fn host_launchd_jobs_run_main(programs: Option<&[LaunchdProgram]>) -> Vec<InvariantResult> {
    const ID: &str = "host.launchd_jobs_run_main";
    let Some(programs) = programs else {
        return vec![InvariantResult::unknown(ID, "no LaunchAgents directory on this host")
            .evidence(json!({"measured": false, "n_considered": 0, "why_unmeasured": "no ~/Library/LaunchAgents"}))];
    };
    let stale: Vec<&LaunchdProgram> = programs.iter().filter(|p| p.verdict == "stale").collect();
    if stale.is_empty() {
        return vec![InvariantResult::pass(ID)
            .evidence(json!({"measured": true, "n_considered": programs.len(), "programs": programs}))];
    }
    stale
        .iter()
        .map(|p| {
            InvariantResult::fail(
                ID,
                "every com.amux.* launchd job runs the bytes on origin/main",
                format!(
                    "{} runs {}, which differs from origin/main and whose checkout has been behind main for {} min; \
                     point the job at ~/.amux/activation-source (the builder keeps it on main)",
                    p.job, p.path, p.behind_s.unwrap_or(0) / 60
                ),
            )
            .entity(format!("{} {}", p.job, p.path))
            .evidence(json!({"measured": true, "n_considered": programs.len(), "program": p}))
        })
        .collect()
}

pub fn host_no_process_hoards_memory(m: Option<&crate::runtime_jobs::host_guard::MemoryHolders>) -> Vec<InvariantResult> {
    const ID: &str = "host.no_process_hoards_memory";
    let Some(m) = m else {
        return vec![InvariantResult::unknown(ID, "the host guard has not sampled process footprints yet")];
    };
    if !m.measured {
        return vec![InvariantResult::unknown(
            ID,
            m.why_unmeasured.clone().unwrap_or_else(|| "process footprints were not measured".into()),
        )
        .evidence(json!({"measured": false, "n_considered": m.n_considered}))];
    }
    if m.ram_total_mb.is_none() {
        // Footprints were read; only the RAM total that turns them into a
        // share was not, so the share test is what went unmeasured.
        return vec![InvariantResult::unknown(ID, "the host's RAM total was not read, so no footprint can be judged as a share of it")
            .evidence(json!({"measured": true, "n_considered": m.n_considered, "ram_total_mb": null,
                             "why_unmeasured": "RAM total unread"}))];
    }
    let mut out: Vec<InvariantResult> = m
        .hogs
        .iter()
        .map(|h| {
            let remedy = if h.kind == "system" {
                "a macOS daemon: a restart of that process or a reboot frees it, and that is the owner's call"
            } else {
                "not a worker: whoever owns it decides whether it restarts"
            };
            InvariantResult::fail(
                ID,
                format!("no non-worker process holds {:.0}% or more of RAM by footprint for {}s", 100.0 * m.hog_share, m.hog_secs),
                format!(
                    "{} ({}) has held a {:.1} GB footprint ({:.0}% of RAM, {:.1} GB resident) for {}s; {}",
                    h.name,
                    crate::runtime_jobs::host_guard::kind_phrase(&h.kind, h.worker.as_deref()),
                    h.footprint_mb / 1024.0,
                    100.0 * h.share_of_ram,
                    h.resident_mb / 1024.0,
                    h.held_over_share_s.unwrap_or(0),
                    remedy,
                ),
            )
            .entity(crate::runtime_jobs::host_guard::holder_key(h))
            .evidence(json!({"holder": h, "measured": true, "n_considered": m.n_considered, "sampled_at": m.sampled_at}))
        })
        .collect();
    out.extend(m.cleared.iter().map(|c| {
        InvariantResult::pass(ID).entity(c.key.clone()).evidence(json!({"cleared_at": c.cleared_at}))
    }));
    if m.hogs.is_empty() {
        out.push(InvariantResult::pass(ID).evidence(json!({
            "measured": true, "n_considered": m.n_considered, "largest": m.largest,
            "hog_share": m.hog_share, "hog_secs": m.hog_secs,
        })));
    }
    out
}

/// The after-the-fact half of AMUX-3397: a fresh `.panic` artifact in the
/// diagnostic-reports directory means the host died out from under the fleet,
/// and the incident should be READ off amux instead of reconstructed from
/// "every lane's uptime reset at once". One result per file, entity-keyed on
/// the filename, so each panic is exactly one incident (the store's dedupe)
/// and each HEALS when its file ages past the dwell window — stale files get
/// an explicit entity-keyed pass, which is what resolves the incident row.
pub fn no_fresh_kernel_panic(
    panics: &[(String, f64)],
    window_s: f64,
    now: f64,
) -> Vec<InvariantResult> {
    const ID: &str = "host.no_fresh_kernel_panic";
    if panics.is_empty() {
        return vec![InvariantResult::pass(ID)];
    }
    panics
        .iter()
        .map(|(name, age_s)| {
            if *age_s < window_s {
                InvariantResult::fail(
                    ID,
                    "no kernel panic artifact inside the dwell window".to_string(),
                    format!(
                        "{name} is {:.1}h old — the host kernel panicked and the whole fleet \
                         died at once (the 08-19 memory-exhaustion panic was invisible to \
                         every amux instrument: AMUX-3396). Read the artifact for the memory \
                         state at death; this stays visible {:.0} days (AMUX_PANIC_FRESH_S) \
                         so it cannot scroll away unacknowledged.",
                        age_s / 3600.0,
                        window_s / 86400.0,
                    ),
                )
                .entity(name.as_str())
                .evidence(json!({"file": name, "age_h": age_s / 3600.0}))
                // The dwell is the point, so SAY when it ends (AMUX-3645).
                // Without this the auto-filed card reads "failing across N
                // evaluations and has not self-healed", which is true and
                // reads as an escalating fault; the honest reading is "held
                // red on purpose until <date>, no action accelerates it".
                // `now` is a PARAMETER, not a clock read in here. The ages in
                // `panics` were measured against the caller's clock, and a
                // second time source would disagree with them by however long
                // the directory scan took. It also keeps this a pure function,
                // so the cell below can assert an exact epoch rather than a
                // tolerance around whatever the test machine's clock said.
                .heals_at(now - age_s + window_s)
            } else {
                InvariantResult::pass(ID).entity(name.as_str())
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 6e. Is the invariant system's OWN evaluation log bounded? (AMUX-3489)
// ---------------------------------------------------------------------------

/// INCIDENT (AMUX-3489, 2026-08-22): `_amux_invariant_result` reached 8M rows
/// (~2GB of DB) — the 7-day flat retention was working exactly as written
/// while 15 invariants x per-entity fan-out wrote ~13 green heartbeats a
/// second. Nothing watched the watcher: the table that exists to make
/// failures visible was itself growing invisibly, and it surfaced only
/// because a perf calibration tripped over a 20-minute `.backup`.
///
/// The check is a row budget, not a growth ratio, because the healthy state
/// after differential retention is small and roughly constant (~50k rows);
/// any sustained excursion past the budget means retention broke or a new
/// fan-out multiplied the write rate.
pub fn result_log_bounded(rows: i64, budget: i64, oldest_age_s: f64) -> Vec<InvariantResult> {
    const ID: &str = "store.result_log_bounded";
    if rows <= budget {
        return vec![InvariantResult::pass(ID)];
    }
    vec![InvariantResult::fail(
        ID,
        format!("evaluation log holds <= {budget} rows (differential retention: pass 1h, fail 7d)"),
        format!(
            "{rows} rows in _amux_invariant_result (oldest {:.0}s old) — either the \
             opportunistic trim in invariants/store.rs stopped running, or a new \
             per-entity fan-out multiplied the write rate past what the batch cap \
             drains. A fresh deploy of AMUX-3489 legitimately shows this while the \
             8M-row backlog drains (~3h); sustained past that, it is real.",
            oldest_age_s,
        ),
    )
    .evidence(json!({"rows": rows, "budget": budget, "oldest_age_s": oldest_age_s}))]
}

// ---------------------------------------------------------------------------
// 6b2. Does the CURRENT staged-guard reach every checkout? (AF-410)
//
// RESTORED under AF-943, 2026-09-20. This check and its whole test module
// shipped under AF-410 (0b6b4dfe) and were silently dropped ~10 hours later by
// 9c17d990, an unrelated commit whose own message says "checks.rs / monitor.rs
// taken WHOLESALE from #182" to resolve a merge conflict around subagent
// lifecycle tracking. Nothing in that commit's message acknowledges the loss,
// and no other invariant covers the same ground. See AF-943 for the discovery.
// ---------------------------------------------------------------------------

/// One checkout's observed staged-guard, rolled up from `guard_verdicts`.
#[derive(Debug, Clone)]
pub struct GuardCheckout {
    /// Worktree top-level the hook reported running in.
    pub dir: String,
    /// Highest `GUARD_VERSION` that checkout has reported in the window.
    pub version: i64,
    /// Firings on that version.
    pub runs: i64,
    /// Distinct lanes served by it.
    pub lanes: i64,
}

/// AF-410: a corroboration that never reaches a checkout is not a corroboration.
///
/// REPORTED BY ts-gke, 2026-09-02. The staged-guard named a peer as co-editor of
/// a file ts-gke had just written, and named ts-gke on the mirror case, twice in
/// one hour. Their structural read is the valuable part and it is right: the
/// guard pairs whoever was ACTIVE with whoever was WRITING, so on a shared
/// checkout the lane running greps and test sweeps across the tree is the default
/// suspect for any file whose mtime moves — precisely the lane least likely to
/// have written it. False positives concentrate on careful readers.
///
/// THE FIRST-ORDER CAUSE WAS NOT THE ALGORITHM. Both corroborations built for
/// exactly that case were ABSENT from the copy that fired: `_never_wrote`
/// (MC-1561 — the named session has no commit to this path carrying their
/// trailer) and `_nothing_in_dispute` (AF-391). The live Mixpeek guard was 766
/// lines at `GUARD_VERSION` 9; the amux source was 1111 at 11. `.githooks/` is a
/// VENDORED, TRACKED copy no installer writes.
///
/// MEASURED, 14 days of `guard_verdicts`: Mixpeek 689 firings across 31 lanes on
/// version 9 while amux ran 11. Top of that list is `mixpeek-cicd` at 231 —
/// MC-1561 is mixpeek-cicd's OWN card, so the lane that reported the
/// reader-vs-writer bug was served a guard without its fix 231 times. Ethos rule
/// 1 in its exact shape: the capability existed and did not reach.
///
/// WHY NOTHING ALARMED. The server has had this data all along — the hook POSTs
/// `guard_version` on every run and it is stored per `dir`. But the staleness
/// test is `hook_is_outdated(v, has_op) = v < 2 && !has_op` (api/git_guard.rs), a
/// floor set when 2 was current, so all 689 version-9 firings read as fine. A
/// constant floor cannot express "9 when the fleet is at 11".
///
/// THE FLOOR HERE IS THE FLEET MAXIMUM, NOT A CONSTANT. That is the whole design:
/// every future version bump covers itself with no edit here, so this check
/// cannot rot into the thing it replaced.
///
/// TWO CASES THAT MUST NOT READ AS HEALTH, both rule 4:
/// - **No versioned checkout reported.** `Unknown`, never `Pass`. Version 0 is
///   `git-shared-guard.py`, a different client that legitimately sends no
///   version; a checkout that only ever reports 0 has not been measured for this,
///   and calling it current would be a wrong answer rather than a missing one.
/// - **Exactly one checkout reported.** Uniformity across a set of one is
///   vacuous: the check structurally cannot fail, so a `Pass` would be a green
///   that means nothing (rule 7). It reports `Unknown` and says which.
pub fn guard_reaches_every_checkout(checkouts: &[GuardCheckout]) -> Vec<InvariantResult> {
    const ID: &str = "hooks.guard_reaches_every_checkout";
    let versioned: Vec<&GuardCheckout> = checkouts.iter().filter(|c| c.version >= 1).collect();
    if versioned.is_empty() {
        return vec![InvariantResult::unknown(
            ID,
            "no checkout reported a versioned staged-guard in the window — version 0 is \
             git-shared-guard.py, a different client that sends none, so there is nothing \
             here to compare (not measured; not a clean bill)",
        )
        .evidence(json!({"measured": false, "n_considered": 0,
                         "why_unmeasured": "no guard_verdicts row carried guard_version >= 1"}))];
    }
    let newest = versioned.iter().map(|c| c.version).max().unwrap_or(0);
    if versioned.len() < 2 {
        return vec![InvariantResult::unknown(
            ID,
            format!(
                "only one checkout ({}) reported a versioned staged-guard, at {newest} — \
                 uniformity across a set of one cannot fail, so a pass here would carry no \
                 information",
                versioned[0].dir
            ),
        )
        .evidence(
            json!({"measured": false, "n_considered": 1, "newest_version": newest,
                         "why_unmeasured": "a single checkout makes the comparison vacuous"}),
        )];
    }
    let mut lagging: Vec<&GuardCheckout> = versioned
        .iter()
        .copied()
        .filter(|c| c.version < newest)
        .collect();
    lagging.sort_by_key(|c| (-c.runs, c.dir.clone()));
    if lagging.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(json!({
            "measured": true,
            "n_considered": versioned.len(),
            "newest_version": newest,
            "checkouts": versioned.iter().map(|c| json!({
                "dir": c.dir, "version": c.version, "runs": c.runs, "lanes": c.lanes
            })).collect::<Vec<_>>(),
        }))];
    }
    lagging
        .iter()
        .map(|c| {
            InvariantResult::fail(
                ID,
                format!("every checkout runs staged-guard {newest}, the newest the fleet reports"),
                format!(
                    "{} runs GUARD_VERSION {} ({} behind): {} firings across {} lanes were \
                     served it. Every fix landed between {} and {} is absent there — a \
                     corroboration that does not reach a checkout does not exist for the \
                     lanes in it. Graft the current source into that checkout's hook path \
                     (its copy may be vendored and tracked, in which case no installer \
                     writes it and the owning lane has to commit it).",
                    c.dir,
                    c.version,
                    newest - c.version,
                    c.runs,
                    c.lanes,
                    c.version,
                    newest,
                ),
            )
            // One incident per checkout, not one flapping fleet-wide incident.
            .entity(c.dir.clone())
            .evidence(json!({
                "measured": true,
                "n_considered": versioned.len(),
                "dir": c.dir,
                "version": c.version,
                "newest_version": newest,
                "versions_behind": newest - c.version,
                "runs": c.runs,
                "lanes": c.lanes,
                "source": "scripts/git-hooks/amux-staged-guard",
            }))
        })
        .collect()
}

#[cfg(test)]
mod guard_reach_tests {
    use super::*;

    fn co(dir: &str, version: i64, runs: i64, lanes: i64) -> GuardCheckout {
        GuardCheckout {
            dir: dir.to_string(),
            version,
            runs,
            lanes,
        }
    }

    fn ev(r: &InvariantResult) -> &serde_json::Value {
        &r.evidence
    }

    #[test]
    fn no_versioned_checkout_is_unknown_not_pass() {
        let out = guard_reaches_every_checkout(&[]);
        assert_eq!(out[0].status, Status::Unknown);
        assert_eq!(ev(&out[0])["measured"], json!(false));
        assert_eq!(ev(&out[0])["n_considered"], json!(0));
    }

    /// Version 0 is git-shared-guard.py, a DIFFERENT client that legitimately
    /// sends no version. A checkout that only ever reports 0 has not been
    /// measured for this; calling it maximally stale would be a wrong answer.
    #[test]
    fn version_zero_alone_is_unmeasured_not_maximally_stale() {
        let out = guard_reaches_every_checkout(&[co("/a", 0, 300, 30), co("/b", 0, 5, 1)]);
        assert_eq!(out[0].status, Status::Unknown);
        assert_eq!(ev(&out[0])["measured"], json!(false));
    }

    /// A version-0 row sitting BESIDE real ones must not drag the floor down or
    /// appear as a lagging checkout of its own.
    #[test]
    fn version_zero_beside_versioned_checkouts_is_excluded_from_both_sides() {
        let out = guard_reaches_every_checkout(&[
            co("/shared-guard-only", 0, 338, 33),
            co("/a", 11, 10, 2),
            co("/b", 11, 10, 2),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, Status::Pass);
        assert_eq!(
            ev(&out[0])["n_considered"],
            json!(2),
            "the version-0 dir is not considered"
        );
        for r in &out {
            assert!(
                !r.observed.contains("shared-guard-only"),
                "not named as lagging: {r:?}"
            );
        }
    }

    /// Rule 7 turned on the check's own output: with one checkout the comparison
    /// structurally cannot fail, so a Pass would be a green that means nothing.
    #[test]
    fn a_single_checkout_cannot_fail_so_it_reports_unknown() {
        let out = guard_reaches_every_checkout(&[co("/only", 11, 900, 40)]);
        assert_eq!(out[0].status, Status::Unknown);
        assert_eq!(ev(&out[0])["measured"], json!(false));
        assert_eq!(ev(&out[0])["n_considered"], json!(1));
        assert!(out[0].observed.contains("vacuous") || out[0].observed.contains("cannot fail"));
    }

    #[test]
    fn uniform_checkouts_pass_and_say_how_many_were_compared() {
        let out = guard_reaches_every_checkout(&[co("/a", 11, 100, 5), co("/b", 11, 20, 2)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, Status::Pass);
        assert_eq!(ev(&out[0])["measured"], json!(true));
        assert_eq!(ev(&out[0])["n_considered"], json!(2));
        assert_eq!(ev(&out[0])["newest_version"], json!(11));
    }

    /// THE SPECIMEN, from guard_verdicts over the 14 days to 2026-09-02.
    #[test]
    fn the_af410_specimen_names_mixpeek_two_versions_behind() {
        let out = guard_reaches_every_checkout(&[
            co("/Users/owner/Dev/mixpeek", 9, 689, 31),
            co("/Users/owner/Dev/amux", 11, 165, 8),
        ]);
        assert_eq!(out.len(), 1, "one incident, for the one lagging checkout");
        assert_eq!(out[0].status, Status::Fail);
        assert_eq!(out[0].entity_key, "/Users/owner/Dev/mixpeek");
        assert_eq!(ev(&out[0])["versions_behind"], json!(2));
        assert_eq!(ev(&out[0])["runs"], json!(689));
        assert_eq!(ev(&out[0])["lanes"], json!(31));
        // The blast radius belongs in the message, not only the evidence blob:
        // "9 days stale" is not actionable, "689 firings across 31 lanes" is.
        assert!(out[0].observed.contains("689"), "{}", out[0].observed);
        assert!(out[0].observed.contains("31 lanes"), "{}", out[0].observed);
    }

    /// Two lagging checkouts are two incidents, keyed by dir — not one
    /// fleet-wide incident that flaps as they are fixed one at a time.
    #[test]
    fn each_lagging_checkout_is_its_own_incident() {
        let out = guard_reaches_every_checkout(&[
            co("/Users/owner/Dev/mixpeek", 9, 689, 31),
            co("/Users/owner/Dev/amux-GTM", 10, 1, 1),
            co("/Users/owner/Dev/amux", 11, 165, 8),
        ]);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|r| r.status == Status::Fail));
        let keys: Vec<&str> = out.iter().map(|r| r.entity_key.as_str()).collect();
        assert!(keys.contains(&"/Users/owner/Dev/mixpeek"));
        assert!(keys.contains(&"/Users/owner/Dev/amux-GTM"));
        // Busiest first: the checkout serving 689 firings outranks the one serving 1.
        assert_eq!(out[0].entity_key, "/Users/owner/Dev/mixpeek");
    }

    /// The floor must MOVE. This is the property that stops this check rotting
    /// into `guard_version < 2`, the constant it replaces: bump every checkout
    /// past today's newest and it still passes, with no edit here.
    #[test]
    fn the_floor_is_the_fleet_maximum_not_a_constant() {
        let out = guard_reaches_every_checkout(&[co("/a", 40, 10, 1), co("/b", 40, 10, 1)]);
        assert_eq!(out[0].status, Status::Pass);
        assert_eq!(ev(&out[0])["newest_version"], json!(40));
        // ... and one behind at that height still fails.
        let out = guard_reaches_every_checkout(&[co("/a", 39, 10, 1), co("/b", 40, 10, 1)]);
        assert_eq!(out[0].status, Status::Fail);
        assert_eq!(ev(&out[0])["versions_behind"], json!(1));
    }
}

// ---------------------------------------------------------------------------
// 6c. Are session reports ATTRIBUTED? (AF-67)
// ---------------------------------------------------------------------------

/// INCIDENT (AF-67, 2026-08-16): 77% of all mutating requests in 24h carried no
/// `X-Amux-Session`, dominated by `POST /api/sessions/<n>/report` -- 7,708 of
/// them, from lanes still running the pre-AMUX-2936 inline hook. The attributed
/// share was 0.0% in EVERY one of the last 12 hours across 40 lanes.
///
/// Nothing automated could see it. `autofix` reads only `status >= 500` from the
/// request log, and a report POST is a 200; none of the 13 live invariants
/// expressed attribution. The signal was in the store the whole time and the
/// only reason it surfaced is that a human-triggered sweep happened to be named
/// `unattributed-http`. That is ethos rule 4 exactly: a tag in a store the
/// reader never opens is the same as no tag.
///
/// WHY THIS SIGNAL AND NOT "unattributed writes" GENERALLY: a rate needs a
/// threshold, and a threshold below the baseline is not a detector (the
/// spin-catcher lesson). Unattributed writes are legitimately non-zero forever
/// -- the dashboard and the iPhone PWA have no session to declare. A session
/// REPORT is different: it is emitted by `hook-report.sh`, which always sends
/// the header, so the healthy value is structurally ZERO and no parameter has to
/// be guessed. It also doubles as the AMUX-2936 uptake meter: as lanes recycle
/// onto the new hook this falls on its own, and the breach clearing IS the
/// remediation landing.
/// INCIDENT: the Send button sat greyed out and the Pages tab sat on
/// "Loading..." (owner, 2026-10-29), each because a request's receipt never
/// settled, and nothing anywhere said so until the owner screenshotted it.
///
/// INVARIANT: no client reports a control or view that stayed stuck within
/// `window_s`. `rows` is the server's tally (api::ui_stuck_snapshot): verdict
/// -> (count, last seen, kind, client). Fails naming each verdict, so a sweep
/// of the invariants finds the class without anyone watching a screen.
/// verdict -> (count, last seen unix s, last kind, last client): api::ui_stuck_snapshot.
pub type StuckRows = std::collections::BTreeMap<String, (u64, u64, String, String)>;

pub fn controls_do_not_stick(
    rows: Option<&StuckRows>,
    now_s: u64,
    window_s: u64,
) -> Vec<InvariantResult> {
    const ID: &str = "ui.controls_do_not_stick";
    let Some(rows) = rows else {
        return vec![InvariantResult::unknown(ID, "the stuck-UI tally could not be read")];
    };
    let recent: Vec<_> = rows.iter().filter(|(_, v)| now_s.saturating_sub(v.1) <= window_s).collect();
    if recent.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(json!({"verdicts_seen_since_start": rows.len(), "window_s": window_s}))];
    }
    let summary: Vec<String> = recent.iter().map(|(k, v)| format!("{k} x{} ({}, {}s ago)", v.0, v.2, now_s.saturating_sub(v.1))).collect();
    vec![InvariantResult::fail(
        ID,
        "no client reports a control or view that stayed stuck",
        format!("{} stuck-UI verdict(s) in the last {}h: {}. Grep server-rs.log for \"client UI stuck\" for the payloads.",
            recent.len(), window_s / 3600, summary.join("; ")),
    )
    .evidence(json!({
        "window_s": window_s,
        "verdicts": recent.iter().map(|(k, v)| json!({"verdict": k, "count": v.0, "last_ts": v.1, "kind": v.2, "client": v.3})).collect::<Vec<_>>(),
    }))]
}

pub fn reports_are_attributed(total: i64, unattributed: i64) -> Vec<InvariantResult> {
    const ID: &str = "hooks.reports_are_attributed";
    // No reports at all is not health: it is the control plane being down, which
    // `session.self_reports_landing` owns. Unknown here rather than a false pass.
    if total <= 0 {
        return vec![InvariantResult::unknown(
            ID,
            "no session reports in the window — see session.self_reports_landing",
        )];
    }
    if unattributed == 0 {
        return vec![
            InvariantResult::pass(ID).evidence(json!({"reports": total, "unattributed": 0}))
        ];
    }
    let pct = 100.0 * unattributed as f64 / total as f64;
    vec![InvariantResult::fail(
        ID,
        "every session report carries X-Amux-Session (hook-report.sh always sends it)",
        format!(
            "{unattributed} of {total} reports ({pct:.1}%) are UNATTRIBUTED — those lanes are \
             running the pre-AMUX-2936 inline hook, which posts no header and no model/tokens. \
             Hook config loads at SESSION START, so they cannot be fixed in place; they clear \
             only as lanes restart. This falling to 0 is what AMUX-2936 being in effect looks like."
        ),
    )
    .evidence(json!({
        "reports": total, "unattributed": unattributed, "pct_unattributed": pct,
        "card": "AF-67", "remedy": "lane restart picks up ~/.amux/hook-report.sh",
    }))]
}

// ---------------------------------------------------------------------------
// 6b. Are the report hooks WIRED to that script at all? (AMUX-2936)
// ---------------------------------------------------------------------------

/// One report-hook entry as configured in `~/.claude/settings.json`.
pub struct ReportHookEntry {
    /// `Stop` | `UserPromptSubmit` | `PostToolUse` | ...
    pub event: String,
    pub command: String,
    /// `None` = the group carries no `matcher` key at all.
    pub matcher: Option<String>,
}

/// INCIDENT (AMUX-2936, 2026-08-15): three implementations of "report state to
/// amux" existed — `~/.amux/hook-report.sh` (the good one: state + model +
/// tokens), `~/.amux/amux-report.sh`, and inline one-liners. Global
/// `settings.json` pointed at the INLINE one-liners, which POST only
/// `{state, source}`. So **model and tokens read zero fleet-wide**, and tokens
/// is auto-compact's only input (D5 / AMUX-2829) — lanes ran to the context wall
/// with the policy never called. `hook-report.sh` itself was correct and
/// untouched the entire time.
///
/// Which is exactly why the sha check above CANNOT be the whole answer: it would
/// have passed, green, every hour of that regression, because the file it
/// compares was never the broken thing. Shipping only the near-copy would be a
/// check that cannot fail on the incident that motivated it — the purest form of
/// ethos rule 7, certified by its own incident report.
///
/// INVARIANT: every report hook configured in settings.json actually INVOKES
/// `hook-report.sh`; every edge in [`CANONICAL_REPORT_HOOKS`] is present with
/// the right mode (the count lives in that list, not in this sentence — it read
/// "six" while the set was seven, AMUX-4783);
/// and (the documented second trap, AMUX-2538) a tool event's entry carries a
/// matcher that is a valid REGEX — `"*"` is not one, and an entry without one is
/// silently ignored. A Stop-only config used to pass this check while prompt
/// activation and subagent counts were completely unwired.
///
/// Selection is by "does this command mention the report script or the report
/// ENDPOINT", so a fork is INSIDE the denominator rather than filtered out of
/// it — a wiring check that only looks at correctly-wired entries can only pass.
/// The canonical status hooks, as `(event, required mode arguments)`.
///
/// A SECOND COPY of `canonical()` in
/// `scripts/hooks/install-claude-status-hooks.py`, and it drifted exactly as
/// you would expect (AMUX-4783). AMUX-4723 added `Notification` to the
/// installer; this list stayed at six, so once the hook was correctly
/// installed the invariant reported the CORRECT configuration as broken:
/// "Notification: amux report command is on a non-canonical lifecycle event",
/// failing continuously in production. In the other direction, while
/// Notification was MISSING, this list could only pass — a check cannot notice
/// the absence of an event it has never heard of.
///
/// It stays a Rust copy on purpose: the invariant has to run on a box with no
/// repo (the cloud image), so it cannot read the Python at check time. The
/// drift is closed at TEST time instead, where the repo is always present:
/// `canonical_report_hooks_match_the_installer` parses the installer and
/// requires the two to agree in both directions. That is the same placement
/// rule the byte-identity checks use — compare where the source exists, and
/// degrade honestly where it does not.
/// A SLICE, not `[_; 7]`. With the length in the type, adding a hook is three
/// edits (installer, list, count) and removing one is a compile error that
/// never reaches the drift test below — so the count would be doing the
/// checking, badly, in the one place a reader is least likely to read. The
/// length lives in the list, and `canonical_report_hooks_match_the_installer`
/// is what holds it to the installer.
pub const CANONICAL_REPORT_HOOKS: &[(&str, &str)] = &[
    ("SessionStart", "subagent-reset session-start-hook"),
    ("UserPromptSubmit", "active prompt-hook"),
    ("PostToolUse", "active tool-hook"),
    ("Stop", "idle stop-hook"),
    ("Notification", "blocked notification-hook"),
    ("SubagentStart", "subagent-start subagent-start-hook"),
    ("SubagentStop", "subagent-stop subagent-stop-hook"),
];

pub fn report_hooks_wired(entries: Result<Vec<ReportHookEntry>, String>) -> Vec<InvariantResult> {
    const ID: &str = "hooks.report_hooks_wired";
    let entries = match entries {
        Err(e) => return vec![InvariantResult::unknown(ID, e)],
        Ok(v) => v,
    };
    if entries.is_empty() {
        // Not a Fail: a container or a fresh box legitimately has no amux hooks
        // in ~/.claude/settings.json, and ACTUAL absence of reports already
        // fails `session.self_reports_landing` on the outcome. Named here so the
        // reader is routed there instead of concluding nothing checks it.
        return vec![InvariantResult::unknown(
            ID,
            "no report hook configured in ~/.claude/settings.json (absence of \
             reports is covered by session.self_reports_landing)",
        )];
    }
    let mut broken: Vec<String> = Vec::new();
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let required = CANONICAL_REPORT_HOOKS;
    for e in &entries {
        let wired = e.command.contains("hook-report.sh");
        // A tool event without a valid regex matcher is INERT — it parses, it
        // reads as configured, and it never fires. Lifecycle events take none.
        let tool_event = matches!(e.event.as_str(), "PreToolUse" | "PostToolUse");
        let matcher_ok = !tool_event
            || e.matcher
                .as_deref()
                .is_some_and(|m| regex::Regex::new(m).is_ok());
        let expected_mode = required.iter().find(|(event, _)| *event == e.event);
        let mode_ok = expected_mode.is_some_and(|(_, args)| e.command.contains(args));
        if !wired {
            broken.push(format!(
                "{}: does not invoke hook-report.sh (an inline reimplementation — this is the \
                 fork that zeroed model+tokens fleet-wide)",
                e.event
            ));
        }
        if !matcher_ok {
            broken.push(match e.matcher.as_deref() {
                None => format!(
                    "{}: tool event with NO matcher — the entry is inert",
                    e.event
                ),
                Some(m) => format!(
                    "{}: matcher {m:?} is not a valid regex — the entry is inert (use \".*\")",
                    e.event
                ),
            });
        }
        if !mode_ok {
            broken.push(match expected_mode {
                Some((_, args)) => format!(
                    "{}: hook-report.sh is invoked with the wrong mode (expected {args:?})",
                    e.event
                ),
                None => format!(
                    "{}: amux report command is on a non-canonical lifecycle event",
                    e.event
                ),
            });
        }
        let mut row = json!({
            "event": e.event,
            "invokes_hook_report": wired,
            "matcher_ok": matcher_ok,
            "mode_ok": mode_ok,
            "matcher": e.matcher,
        });
        if !wired || !matcher_ok || !mode_ok {
            // Only for FAILING rows, and only a head: enough to identify the
            // fork, without dumping a user's settings file into an API response.
            let head: String = e.command.chars().take(120).collect();
            row["command_head"] = json!(head);
        }
        rows.push(row);
    }
    for &(event, args) in required {
        let covered = entries.iter().any(|e| {
            e.event == event
                && e.command.contains("hook-report.sh")
                && e.command.contains(args)
                && (event != "PostToolUse"
                    || e.matcher
                        .as_deref()
                        .is_some_and(|m| regex::Regex::new(m).is_ok()))
        });
        if !covered {
            broken.push(format!(
                "{event}: missing canonical hook (expected hook-report.sh {args})"
            ));
        }
    }
    let evidence = json!({ "entries": rows });
    if broken.is_empty() {
        vec![InvariantResult::pass(ID).evidence(evidence)]
    } else {
        vec![InvariantResult::fail(
            ID,
            // COUNTED, not spelled. This read "all six lifecycle hooks" while
            // the set was seven, so the sentence disagreed with the list
            // directly beneath it and a reader could not tell which was stale.
            format!(
                "all {} lifecycle hooks invoke ~/.amux/hook-report.sh with canonical modes, \
                 and tool events carry a valid regex matcher",
                required.len()
            ),
            broken.join("; "),
        )
        .evidence(evidence)]
    }
}

/// The large-read router is useful only when Claude actually invokes it before
/// both relevant tools. This is separate from the byte-identity invariant: the
/// report-hook incident proved that a perfect installed script can stay dark
/// for months when settings point somewhere else.
pub fn large_read_hooks_wired(
    entries: Result<Vec<ReportHookEntry>, String>,
) -> Vec<InvariantResult> {
    const ID: &str = "hooks.large_read_guard_wired";
    let entries = match entries {
        Err(e) => return vec![InvariantResult::unknown(ID, e)],
        Ok(v) if v.is_empty() => {
            return vec![InvariantResult::unknown(
                ID,
                "no large-read router configured in ~/.claude/settings.json",
            )]
        }
        Ok(v) => v,
    };

    let mut broken = Vec::new();
    let mut read_matches = 0usize;
    let mut bash_matches = 0usize;
    let mut rows = Vec::new();
    for entry in &entries {
        let regex = entry
            .matcher
            .as_deref()
            .and_then(|raw| regex::Regex::new(raw).ok());
        let matches_read = regex.as_ref().is_some_and(|re| re.is_match("Read"));
        let matches_bash = regex.as_ref().is_some_and(|re| re.is_match("Bash"));
        let overbroad = regex.as_ref().is_some_and(|re| {
            ["Write", "Edit", "Glob", "Grep", "WebFetch"]
                .iter()
                .any(|tool| re.is_match(tool))
        });
        let event_ok = entry.event == "PreToolUse";
        let command_ok = entry.command.contains("large-read-guard.py");
        if event_ok && command_ok && !overbroad {
            read_matches += usize::from(matches_read);
            bash_matches += usize::from(matches_bash);
        }
        if !event_ok {
            broken.push(format!("{}: router must run at PreToolUse", entry.event));
        }
        if regex.is_none() {
            broken.push(format!(
                "{}: missing or invalid regex matcher — the entry is inert",
                entry.event
            ));
        } else if overbroad {
            broken.push(format!(
                "{}: matcher {:?} runs the filesystem probe for unrelated tools",
                entry.event, entry.matcher
            ));
        } else if !matches_read && !matches_bash {
            broken.push(format!(
                "{}: matcher {:?} reaches neither Read nor Bash",
                entry.event, entry.matcher
            ));
        }
        if !command_ok {
            broken.push(format!(
                "{}: does not invoke large-read-guard.py",
                entry.event
            ));
        }
        rows.push(json!({
            "event": entry.event,
            "matcher": entry.matcher,
            "matches_read": matches_read,
            "matches_bash": matches_bash,
            "overbroad": overbroad,
            "command_ok": command_ok,
        }));
    }
    if read_matches != 1 {
        broken.push(format!(
            "Read must invoke the router exactly once (found {read_matches})"
        ));
    }
    if bash_matches != 1 {
        broken.push(format!(
            "Bash must invoke the router exactly once (found {bash_matches})"
        ));
    }

    let evidence = json!({
        "entries": rows,
        "read_matches": read_matches,
        "bash_matches": bash_matches,
    });
    if broken.is_empty() {
        vec![InvariantResult::pass(ID).evidence(evidence)]
    } else {
        vec![InvariantResult::fail(
            ID,
            "PreToolUse routes Read and Bash exactly once through large-read-guard.py",
            broken.join("; "),
        )
        .evidence(evidence)]
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Pipeline: a delivered user prompt must reach the board (AMUX-3148).
// ---------------------------------------------------------------------------

/// One session's capture-pipeline health over the recent window.
///
/// `cardable` and `carded` are counted over the SAME predicate the mint uses —
/// `title_from_prompt(text).is_some()` — computed in the monitor, so this
/// invariant's denominator can never disagree with what the mint would have
/// carded (the ethos view/predicate rule: copy the filter from the code that
/// acts, never re-derive a plausible-looking one). Exact distinct text—not time
/// proximity—separates a transport retry from another command.
#[derive(Debug, Clone)]
pub struct SessionPromptStats {
    pub session: String,
    /// User prompts in-window whose text yields a real title (would be carded).
    pub cardable: i64,
    /// Of those, how many actually have a linked capture card.
    pub carded: i64,
    /// Exact distinct cardable prompt bodies in the window.
    pub distinct_cardable: i64,
    /// Seconds between the earliest and latest cardable prompt.
    pub span_s: i64,
}

/// INCIDENT (AMUX-3148): the DIRECT send path minted a ledger card for a human
/// prompt, but the STEERING-QUEUE deliverer did not — so a prompt to a BUSY lane
/// (most prompts to an active agent) was delivered and left no board trace. The
/// `amux` session went from 89 capture cards to zero for a week; `roadtrip` had
/// 25 user prompts and 0 cards. Nothing failed: `cmd_history` recorded the
/// prompt, the lane received it, the send returned success. Only the SEAM — a
/// delivered user prompt vs a board card — disagreed, and no component health
/// check looks there. The mint even names "the cmd_history.card_id NULL rate" as
/// its own detector in a comment, but nothing READ that rate (ethos rule 4: a
/// signal in a store the reader never opens is the same as no signal).
///
/// INVARIANT: a session that received `min_cardable`+ DISTINCT cardable user
/// prompts must have minted at least one capture card. Exact repeats may be
/// transport retries; time proximity alone is not evidence that two different
/// commands are one thought, and deleting them would work against the model.
///
/// The gates are load-bearing and each excludes a real false positive:
/// - `distinct_cardable >= min_cardable`: one `[no-board]` or control prompt (title None)
///   is already excluded from `cardable`; requiring several more excludes a lane
///   that legitimately sent only uncardable text.
/// - `carded == 0`: one card proves the pipeline works for this lane; a low
///   ratio is a separate, quieter concern, not this outage.
#[cfg(test)]
mod capture_pipeline_tests {
    use super::*;

    /// AMUX-4159: isolation is no longer an exemption from the work ledger.
    /// This pure check does not need worker configuration; receiving cardable
    /// owner prompts with no cards is a failure for every worker kind.
    #[test]
    fn uncarded_prompts_fail_for_every_worker_kind() {
        let s = |session: &str| SessionPromptStats {
            session: session.to_string(),
            cardable: 3,
            carded: 0,
            distinct_cardable: 3,
            span_s: 933,
        };
        for lane in ["ordinary", "isolated-raw"] {
            let rs = user_prompts_produce_cards(&[s(lane)], 3);
            assert_eq!(
                rs[0].status,
                Status::Fail,
                "{lane} must announce a dropped board leg"
            );
            assert_eq!(rs[0].entity_key, lane);
            assert!(rs[0].observed.contains("0 carded"), "{}", rs[0].observed);
        }
    }
}

pub fn user_prompts_produce_cards(
    stats: &[SessionPromptStats],
    min_cardable: i64,
) -> Vec<InvariantResult> {
    const ID: &str = "pipeline.user_prompts_card";
    let mut out = Vec::new();
    for s in stats {
        if s.distinct_cardable >= min_cardable && s.carded == 0 {
            out.push(
                InvariantResult::fail(
                    ID,
                    "a delivered cardable user prompt mints a capture card",
                    format!(
                        "{} distinct cardable user prompt(s) ({} total) over {}s, 0 carded — board leg silently dropped",
                        s.distinct_cardable, s.cardable, s.span_s
                    ),
                )
                .entity(&s.session)
                .evidence(serde_json::json!({
                    "session": s.session,
                    "cardable_user_prompts": s.cardable,
                    "distinct_cardable_user_prompts": s.distinct_cardable,
                    "carded": s.carded,
                    "span_s": s.span_s,
                    "class": "capture-pipeline-dropped",
                    "incident": "delivered owner prompt has no linked board card",
                    "fix": "inspect ledger capture verdicts for this session and the direct/queued delivery path",
                })),
            );
        } else {
            out.push(InvariantResult::pass(ID).entity(&s.session));
        }
    }
    if out.is_empty() {
        out.push(InvariantResult::pass(ID));
    }
    out
}

// ---------------------------------------------------------------------------
// 7b. Decomposed task detail is sufficient to execute and close honestly.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DecompositionDetailRow {
    pub id: String,
    pub title: String,
    pub desc: String,
    pub status: String,
    pub session: Option<String>,
    pub creator: String,
    pub item_type: String,
    pub epic: Option<String>,
    pub depends_on: Option<String>,
    pub next_action: Option<String>,
    pub acceptance_criteria: Option<String>,
    pub tags: Vec<String>,
    pub evidence: Option<String>,
    pub closed_at: Option<i64>,
    /// When the card was created, against `ACCEPTANCE_REQUIRED_FROM`.
    pub created: i64,
    /// Registered artifacts (`amux board artifact <ID> <ref>`). A second,
    /// SANCTIONED way to attach terminal evidence that this check used to be
    /// blind to (AMUX-4538).
    pub artifact_count: i64,
}

/// 366c1468 (2026-09-06 12:03) made acceptance criteria mandatory on decompose.
///
/// A row created before it was decomposed under a rule that did not exist, and a
/// TERMINAL one cannot be brought into line without reopening closed work. This
/// check would otherwise carry a permanent red no action can clear, which is
/// ethos rule 3: a constraint with no truthful path forward.
pub const ACCEPTANCE_REQUIRED_FROM: i64 = 1_788_710_637;

/// The priority LEVEL a tag names, in either spelling the fleet actually uses.
///
/// Both are real and neither is a typo. Measured on the live board 2026-09-16:
/// 131 bare (`p1` 67, `p0` 30, `p2` 29, `p3` 5) and 53 prefixed
/// (`priority:P0` 34, `priority:P1` 9, `priority:P2` 8, `priority:P3` 2), so
/// `priority:P0` is the second most common priority tag on the whole board. The
/// check used to match the bare form exactly and case-sensitively, which
/// reported 53 correctly-tagged cards as having no priority. That is the check
/// being wrong about the world rather than the cards being wrong.
///
/// Returns the level so the caller counts DISTINCT levels: one card on this box
/// carries both spellings, and counting tags would have read that as two
/// priorities and failed it for the opposite reason.
fn priority_level(tag: &str) -> Option<char> {
    let t = tag.trim().to_ascii_lowercase();
    let t = t.strip_prefix("priority:").unwrap_or(&t);
    let mut cs = t.chars();
    match (cs.next(), cs.next(), cs.next()) {
        (Some('p'), Some(d @ ('0'..='3')), None) => Some(d),
        _ => None,
    }
}

fn concrete_sentence(text: &str) -> bool {
    text.split_whitespace().count() >= 3
}

fn plain_criteria_valid(raw: Option<&str>) -> bool {
    let Some(raw) = raw else { return false };
    serde_json::from_str::<Vec<String>>(raw).is_ok_and(|criteria| {
        let mut seen = std::collections::HashSet::new();
        (1..=12).contains(&criteria.len())
            && criteria
                .iter()
                .all(|criterion| concrete_sentence(criterion.trim()))
            && criteria
                .iter()
                .all(|criterion| seen.insert(criterion.trim().to_ascii_lowercase()))
    })
}

fn dependency_list_valid(id: &str, raw: Option<&str>) -> bool {
    let Some(raw) = raw else { return true };
    serde_json::from_str::<Vec<String>>(raw).is_ok_and(|dependencies| {
        let mut seen = std::collections::HashSet::new();
        dependencies.iter().all(|dependency| {
            let dependency = dependency.trim();
            !dependency.is_empty() && dependency != id && seen.insert(dependency.to_string())
        })
    })
}

/// A decompose endpoint that requires detail only at write time can still
/// regress through a second producer or a partial legacy write. This reads the
/// durable rows the board actually serves. Its negative test injects every
/// missing field independently, so a green result cannot come from checking
/// only one convenient proxy such as `next_action`.
pub fn decomposed_tasks_have_comprehensive_details(
    rows: &[DecompositionDetailRow],
) -> Vec<InvariantResult> {
    const ID: &str = "board.decomposed_tasks_have_comprehensive_details";
    let mut incomplete = Vec::new();
    let mut grandfathered = Vec::new();
    for row in rows {
        let mut gaps = Vec::new();
        if row.title.trim().is_empty() {
            gaps.push("title");
        }
        if !concrete_sentence(row.desc.trim()) {
            gaps.push("description");
        }
        if row.session.as_deref().is_none_or(|v| v.trim().is_empty()) {
            gaps.push("session");
        }
        if row.creator.trim().is_empty() {
            gaps.push("creator");
        }
        if row.epic.as_deref().is_none_or(|v| v.trim().is_empty()) {
            gaps.push("epic");
        }
        if !dependency_list_valid(&row.id, row.depends_on.as_deref()) {
            gaps.push("dependencies");
        }
        if !crate::db::board_store::KNOWN_TYPES.contains(&row.item_type.as_str())
            || row.item_type == "epic"
        {
            gaps.push("leaf_type");
        }
        if row
            .next_action
            .as_deref()
            .is_none_or(|v| !concrete_sentence(v.trim()))
        {
            gaps.push("next_action");
        }
        if !plain_criteria_valid(row.acceptance_criteria.as_deref()) {
            gaps.push("acceptance_criteria");
        }
        let levels: std::collections::BTreeSet<char> = row
            .tags
            .iter()
            .filter_map(|tag| priority_level(tag))
            .collect();
        if levels.len() != 1 {
            gaps.push("priority");
        }
        if matches!(row.status.as_str(), "done" | "verified") {
            // EITHER sanctioned channel counts. The board takes terminal
            // evidence two ways, the `evidence` field and
            // `amux board artifact <ID> <ref>`, and the worker contract in
            // CLAUDE.md INSTRUCTS every lane to use the second: "Register every
            // file, URL, commit, PR, screenshot or test asset". Reading only the
            // field reported cards as evidence-free that had done exactly what
            // they were told. Measured: TSPIN-2484 and TSPIN-2493, each with an
            // implementation artifact naming a path and a commit.
            let no_field = row.evidence.as_deref().is_none_or(|v| v.trim().is_empty());
            if no_field && row.artifact_count == 0 {
                gaps.push("terminal_evidence");
            }
            if row.closed_at.is_none() {
                gaps.push("closed_at");
            }
        }
        if !gaps.is_empty() {
            let entry = json!({
                "id": row.id,
                "status": row.status,
                "session": row.session,
                "gaps": gaps,
            });
            // GRANDFATHERED, AND STILL COUNTED. A row created before
            // 366c1468 AND already terminal cannot be brought into line: the
            // rule did not exist when it was decomposed, and the work is
            // closed. Failing forever on those is a red no action clears.
            //
            // A pre-rule row that is still LIVE is NOT exempt, which is the
            // whole reason this is not a plain date cutoff: measured on the
            // board 2026-09-16, 18 pre-rule rows are terminal and 6 are live,
            // and a blanket date rule would have excused those 6 while they
            // can still be fixed.
            //
            // They stay in the evidence under their own key, with the count and
            // the cutoff, so the exemption is READ rather than inferred from an
            // absence. An invariant that quietly shrinks its own population is
            // the confident-zero shape this file exists to catch.
            if row.created < ACCEPTANCE_REQUIRED_FROM
                && crate::db::board_store::is_terminal_status(&row.status)
            {
                grandfathered.push(entry);
            } else {
                incomplete.push(entry);
            }
        }
    }
    let evidence = json!({
        "n_considered": rows.len(),
        "incomplete": incomplete.len(),
        "sample": incomplete.iter().take(10).collect::<Vec<_>>(),
        "scope": "every live source=decomposition child, including terminal rows",
        "grandfathered": grandfathered.len(),
        "grandfathered_sample": grandfathered.iter().take(10).collect::<Vec<_>>(),
        "grandfathered_rule": "created before 366c1468 (2026-09-06 12:03, which made acceptance \
                               criteria mandatory on decompose) AND already terminal, so no action \
                               can close the gap. A pre-rule row that is still live is NOT exempt.",
    });
    if incomplete.is_empty() {
        vec![InvariantResult::pass(ID).evidence(evidence)]
    } else {
        vec![InvariantResult::fail(
            ID,
            "every decomposed task carries execution, lineage, priority, acceptance, and terminal evidence detail",
            format!(
                "{} of {} decomposed task(s) are incomplete; see evidence.sample for per-card gaps",
                incomplete.len(),
                rows.len()
            ),
        )
        .evidence(evidence)]
    }
}

#[cfg(test)]
mod decomposition_detail_tests {
    use super::*;

    fn complete() -> DecompositionDetailRow {
        DecompositionDetailRow {
            id: "ATE-1".into(),
            title: "Exercise the complete flow".into(),
            desc: "Drive the real board lifecycle.".into(),
            status: "done".into(),
            session: Some("lane".into()),
            creator: "lane".into(),
            item_type: "code".into(),
            epic: Some("ATE-0".into()),
            depends_on: Some("[]".into()),
            next_action: Some("Run the complete flow".into()),
            acceptance_criteria: Some(
                serde_json::to_string(&vec!["The complete flow passes"]).unwrap(),
            ),
            tags: vec!["p0".into()],
            evidence: Some("crates/amux-server/tests/board_api.rs".into()),
            closed_at: Some(1),
            // AFTER the rule, so the fixture is not silently grandfathered: a
            // default of 0 would put every cell below on the exempt side and
            // the gap assertions would pass by being skipped.
            created: ACCEPTANCE_REQUIRED_FROM + 1,
            artifact_count: 0,
        }
    }

    /// BOTH priority spellings count, because both are real (AMUX-4538).
    ///
    /// Measured on the live board 2026-09-16: 131 bare (`p1` 67, `p0` 30, `p2`
    /// 29, `p3` 5) and 53 prefixed (`priority:P0` 34, `priority:P1` 9,
    /// `priority:P2` 8, `priority:P3` 2). `priority:P0` is the second most
    /// common priority tag on the whole board, so the check matching only the
    /// bare lowercase form was reporting 53 correctly-tagged cards as having no
    /// priority. The cards were right and the check was narrow.
    #[test]
    fn a_priority_tag_counts_in_either_spelling_the_fleet_uses() {
        for tag in ["p1", "P1", "priority:P1", "priority:p1", " p1 "] {
            let mut row = complete();
            row.tags = vec![tag.into()];
            let out = decomposed_tasks_have_comprehensive_details(&[row]);
            assert_eq!(
                out[0].status,
                Status::Pass,
                "{tag:?} is a priority and must count"
            );
        }

        // ONE CARD ON THIS BOX CARRIES BOTH SPELLINGS. Counting tags would read
        // that as two priorities and fail it for the opposite reason, so the
        // check counts distinct LEVELS.
        let mut both = complete();
        both.tags = vec!["p1".into(), "priority:P1".into()];
        assert_eq!(
            decomposed_tasks_have_comprehensive_details(&[both])[0].status,
            Status::Pass,
            "two spellings of the same level are one priority"
        );

        // THE DISCRIMINATION. Two DIFFERENT levels is still ambiguous, and no
        // priority is still a gap; without these the rule could accept anything.
        let mut two = complete();
        two.tags = vec!["p1".into(), "priority:P2".into()];
        assert_eq!(
            decomposed_tasks_have_comprehensive_details(&[two])[0].status,
            Status::Fail
        );
        let mut none = complete();
        none.tags = vec!["needs:you".into(), "p9".into(), "priority:high".into()];
        assert_eq!(
            decomposed_tasks_have_comprehensive_details(&[none])[0].status,
            Status::Fail,
            "p9 and priority:high name no level this board uses"
        );
    }

    /// A REGISTERED ARTIFACT IS TERMINAL EVIDENCE (AMUX-4538).
    ///
    /// The board takes evidence two ways and CLAUDE.md's worker contract
    /// instructs lanes to use the second: "Register every file, URL, commit,
    /// PR, screenshot or test asset with `amux board artifact <ID> <ref>`".
    /// Reading only the `evidence` field reported cards as evidence-free that
    /// had done exactly what they were told. Measured: TSPIN-2484 and
    /// TSPIN-2493, each carrying an implementation artifact naming a path and a
    /// commit, both reported as missing terminal evidence.
    #[test]
    fn a_registered_artifact_satisfies_terminal_evidence() {
        let mut row = complete();
        row.evidence = None;
        row.artifact_count = 1;
        assert_eq!(
            decomposed_tasks_have_comprehensive_details(&[row])[0].status,
            Status::Pass,
            "an artifact is evidence attached the way the contract asks for"
        );

        // NEITHER CHANNEL IS STILL A GAP, or this would accept every closed card.
        let mut bare = complete();
        bare.evidence = None;
        bare.artifact_count = 0;
        let out = decomposed_tasks_have_comprehensive_details(&[bare]);
        assert_eq!(out[0].status, Status::Fail);
        assert!(out[0].observed.contains("1 of 1"), "{:?}", out[0].observed);

        // And a LIVE card is not asked for terminal evidence at all.
        let mut live = complete();
        live.status = "doing".into();
        live.evidence = None;
        live.closed_at = None;
        assert_eq!(
            decomposed_tasks_have_comprehensive_details(&[live])[0].status,
            Status::Pass
        );
    }

    /// A pre-rule TERMINAL row is grandfathered, and still counted (AMUX-4538).
    ///
    /// 366c1468 made acceptance criteria mandatory on decompose. A row created
    /// before it was decomposed under a rule that did not exist, and a closed
    /// one cannot be brought into line without reopening finished work: failing
    /// forever on those is a red no action clears (ethos rule 3).
    ///
    /// A pre-rule row that is still LIVE is NOT exempt, which is why this is not
    /// a plain date cutoff. Measured 2026-09-16: 18 pre-rule rows are terminal
    /// and 6 are live, so a blanket date rule would have excused those 6 while
    /// they can still be fixed.
    #[test]
    fn a_closed_pre_rule_row_is_grandfathered_but_a_live_one_is_not() {
        let mut legacy = complete();
        legacy.id = "OLD-1".into();
        legacy.created = ACCEPTANCE_REQUIRED_FROM - 1;
        legacy.acceptance_criteria = None; // the gap the rule later introduced
        let out = decomposed_tasks_have_comprehensive_details(&[legacy.clone()]);
        assert_eq!(
            out[0].status,
            Status::Pass,
            "a closed pre-rule row cannot be fixed"
        );

        // COUNTED, NOT DISAPPEARED. An invariant that quietly shrinks its own
        // population is the confident-zero shape this file exists to catch.
        let ev = &out[0].evidence;
        assert_eq!(ev["grandfathered"], serde_json::json!(1), "{ev}");
        assert_eq!(
            ev["grandfathered_sample"][0]["id"],
            serde_json::json!("OLD-1"),
            "{ev}"
        );
        assert!(
            ev["grandfathered_rule"]
                .as_str()
                .unwrap_or_default()
                .contains("366c1468"),
            "the exemption must name the commit that created it: {ev}"
        );

        // THE SAME ROW, STILL LIVE, STILL FAILS.
        let mut live = legacy;
        live.status = "doing".into();
        live.closed_at = None;
        let out = decomposed_tasks_have_comprehensive_details(&[live]);
        assert_eq!(
            out[0].status,
            Status::Fail,
            "a pre-rule row that is still open can be fixed"
        );
        assert_eq!(out[0].evidence["grandfathered"], serde_json::json!(0));
    }

    #[test]
    fn complete_decomposed_rows_pass_with_the_population_beside_the_verdict() {
        let out = decomposed_tasks_have_comprehensive_details(&[complete()]);
        assert_eq!(out[0].status, Status::Pass);
        assert_eq!(out[0].evidence["n_considered"], json!(1));
        assert_eq!(out[0].evidence["incomplete"], json!(0));
    }

    #[test]
    fn every_required_detail_can_independently_make_the_invariant_fail() {
        type RemoveDetail = fn(&mut DecompositionDetailRow);
        let cases: [(&str, RemoveDetail); 12] = [
            ("title", |r| r.title.clear()),
            ("description", |r| r.desc = "thin".into()),
            ("session", |r| r.session = None),
            ("creator", |r| r.creator.clear()),
            ("epic", |r| r.epic = None),
            ("dependencies", |r| {
                r.depends_on = Some("[\"ATE-1\"]".into())
            }),
            ("leaf_type", |r| r.item_type = "epic".into()),
            ("next_action", |r| r.next_action = Some("continue".into())),
            ("acceptance_criteria", |r| {
                r.acceptance_criteria = Some("[]".into())
            }),
            ("priority", |r| r.tags.clear()),
            ("terminal_evidence", |r| r.evidence = None),
            ("closed_at", |r| r.closed_at = None),
        ];
        for (expected, mutate) in cases {
            let mut row = complete();
            mutate(&mut row);
            let out = decomposed_tasks_have_comprehensive_details(&[row]);
            assert_eq!(out[0].status, Status::Fail, "{expected}");
            assert!(
                out[0].evidence["sample"][0]["gaps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|gap| gap == expected),
                "the failure must name the exact missing dimension {expected}: {:?}",
                out[0].evidence
            );
        }
    }
}

/// How far back the capture-pipeline check looks, in seconds: bounded by the
/// CURRENT BUILD's uptime, capped at `ceiling_s`.
///
/// WHY THE BUILD EPOCH, not a fixed window (self-correction, 2026-08-15): the
/// check first used a 24h window and fired on SIX healthy lanes because their
/// only uncarded prompts were RESIDUE a prior, buggy build left before the
/// capture fix (13d66f4) deployed. A health check that stays red for hours after
/// the fix is crying wolf — the exact failure that trains people to ignore the
/// invariants dashboard. No fixed window separated the residue cleanly: it was
/// only 1-2h old. The only honest boundary is the running binary itself — count
/// only the prompts THIS build has processed, so a prior build's residue cannot
/// speak for the code running now (the same reason `/health.build` discriminates
/// a code change). A build up only 10min sees only 10min of prompts and usually
/// PASSES for lack of evidence — correct: a fresh build has proven nothing yet.
/// The ceiling bounds a long-lived build's memory so the check reflects recent,
/// not all-time, health.
///
/// Named residual: a break followed by `>ceiling` of silence on a lane goes
/// unflagged, and a build that swaps before accruing `min_cardable` prompts is
/// silent. Both are the innocent-until-current-evidence trade, chosen over the
/// cry-wolf-on-residue trade the fixed window forced.
pub fn capture_lookback_s(uptime_s: i64, ceiling_s: i64) -> i64 {
    uptime_s.clamp(0, ceiling_s.max(0))
}

// ---------------------------------------------------------------------------
// Provider launch: the server launches each provider the way its adapter says.
// ---------------------------------------------------------------------------

/// One provider's server-launch binary against its adapter's, for
/// [`launch_matches_adapter`].
#[derive(Debug, Clone)]
pub struct ProviderLaunch {
    pub provider: String,
    /// First token of the command the SERVER launch builder emits, read from
    /// `session_verbs::launch_base_binary` — the SAME function the launch arms
    /// build from, so this cannot disagree with the launcher.
    pub launch_binary: String,
    /// First token of the provider ADAPTER's `build_command`, or `None` when the
    /// provider has no registered adapter (e.g. `iterm2`).
    pub adapter_binary: Option<String>,
    /// Whether the adapter advertises hooks — carried so the failure can name
    /// the capability the divergence makes untrue.
    pub adapter_hooked: bool,
}

/// INCIDENT (AMUX-3153, RR-0043): ollama was migrated from a bare `ollama run`
/// REPL to `codex --oss --local-provider ollama` in the CLI and the provider
/// ADAPTER, but the SERVER launch path (the `session_verbs` launch match) was
/// left emitting `ollama run`. So a dashboard/API-launched ollama worker got a
/// hookless bare REPL while the adapter's `capabilities()` advertised
/// `hooks=true` — the capability report LIED for that launch path, and nothing
/// joined the two to notice. The launcher and the adapter are two independent
/// command constructions (the D6 seam), and no component health check looks
/// between them (ethos rule 4).
///
/// INVARIANT: for a provider that HAS an adapter, the binary the server launch
/// builder invokes equals the binary the adapter's `build_command` invokes. The
/// adapter is the intended source of truth (RR-0043; the D6 exit is the launcher
/// DELEGATING to `build_command`), so until that delegation lands this asserts
/// the two hand-maintained constructions have not drifted. A mismatch means the
/// launched process differs from what the adapter — and its capability report —
/// describes.
///
/// A provider with no adapter (iterm2) is not a contradiction to flag: it is a
/// gap to close by adding the adapter, so it passes rather than failing. That
/// keeps the failure list to real drift, the same reason `route.callers_have_routes`
/// excludes gateway-owned paths.
pub fn launch_matches_adapter(rows: &[ProviderLaunch]) -> Vec<InvariantResult> {
    const ID: &str = "provider.launch_matches_adapter";
    let mut out = Vec::new();
    for r in rows {
        match &r.adapter_binary {
            None => out.push(InvariantResult::pass(ID).entity(&r.provider)),
            Some(ab) if ab == &r.launch_binary => {
                out.push(InvariantResult::pass(ID).entity(&r.provider))
            }
            Some(ab) => out.push(
                InvariantResult::fail(
                    ID,
                    format!("server launches {} via `{ab}` (its adapter's binary)", r.provider),
                    format!(
                        "server launches `{}` while the adapter builds `{ab}`{} — an \
                         API-launched {} worker differs from what its adapter describes",
                        r.launch_binary,
                        if r.adapter_hooked {
                            " and advertises hooks=true (a bare REPL has none)"
                        } else {
                            ""
                        },
                        r.provider,
                    ),
                )
                .entity(&r.provider)
                .evidence(json!({
                    "provider": r.provider,
                    "launch_binary": r.launch_binary,
                    "adapter_binary": ab,
                    "adapter_hooked": r.adapter_hooked,
                    "class": "launcher-adapter-divergence",
                    "incident": "AMUX-3153/RR-0043: server launch left on bare `ollama run` \
                                 while the adapter moved to codex --oss; the capability report lied",
                    "fix": "align the launch arm with the adapter binary; durable: the launcher \
                            delegates to adapter.build_command (D6 exit)",
                })),
            ),
        }
    }
    if out.is_empty() {
        out.push(InvariantResult::pass(ID));
    }
    out
}

// ---------------------------------------------------------------------------
// Fire-alarm reachability: the owner-alert channel must have a live destination.
// ---------------------------------------------------------------------------

/// The delivery state the owner-alert sender reads to decide where a page goes.
/// The monitor fills this from the SAME config keys and the SAME
/// `push_subscriptions` table the sender uses (`api::alerts`), so this check
/// cannot disagree with the path it describes.
#[derive(Debug, Clone)]
pub struct AlertChannelState {
    pub push_enabled: bool,
    pub push_sub_count: usize,
    pub sms_enabled: bool,
    pub phone_configured: bool,
    /// Email is the destination that needs no manual setup (AMUX-3203): a
    /// connected Gmail account's own inbox reaches the owner. `email_reachable`
    /// is true when AMUX_OWNER_EMAIL is set OR any Gmail account is connected.
    pub email_enabled: bool,
    pub email_reachable: bool,
    /// `owner_alerts` rows written in the lookback window, and how many reached
    /// zero channels. Corroboration, not the verdict: reachability decides
    /// Pass/Fail, but a nonzero drop count turns "config looks unfinished" into
    /// "N real pages were already lost".
    pub recent_alerts: usize,
    pub recent_zero_delivery: usize,
}

/// INCIDENT (AMUX-3203, measured 2026-08-16): both channels were ENABLED yet the
/// owner-alert channel had no destination, 0 `push_subscriptions` and an empty
/// `AMUX_OWNER_PHONE`, so `amux alert` reached nobody. The five most recent pages
/// were a prod-down, a fleet-burn and two security holes, every one dropped
/// silently, while 171 board cards waited on a decision that never escalated.
///
/// The per-alert WARN ("reached ZERO channels", AMUX-3151) fires only WHEN an
/// alert is sent and lands in a log nobody tails, so a disconnected alarm sat
/// load-bearing for weeks. This is the proactive leg: an alarm with no wire to a
/// human is a CONTINUOUS health failure, visible in `/api/health/invariants`
/// without waiting for the next dropped escalation.
///
/// INVARIANT: at least one owner-alert channel is enabled AND has a reachable
/// destination (a registered push subscription, or a configured phone).
///
/// Connecting the destination is the owner's action (the push subscription is
/// created when he grants the PWA notification permission; the phone is his to
/// set), so this REPORTS, it never repairs (ethos rule 8). Both channels
/// deliberately OFF is the owner's own choice to silence the alarm, so that is
/// `Skipped`-with-reason rather than a failure of his config.
pub fn alert_channel_can_deliver(s: &AlertChannelState) -> Vec<InvariantResult> {
    const ID: &str = "alert.channel_can_deliver";
    let push_state = match (s.push_enabled, s.push_sub_count) {
        (false, _) => "disabled (AMUX_URGENT_PUSH=0)".to_string(),
        (true, 0) => "enabled but 0 push subscriptions".to_string(),
        (true, n) => format!("enabled, {n} subscription(s)"),
    };
    let sms_state = match (s.sms_enabled, s.phone_configured) {
        (false, _) => "disabled (AMUX_URGENT_SMS=0)".to_string(),
        (true, false) => "enabled but AMUX_OWNER_PHONE is empty".to_string(),
        (true, true) => "enabled, phone configured".to_string(),
    };
    let email_state = match (s.email_enabled, s.email_reachable) {
        (false, _) => "disabled (AMUX_URGENT_EMAIL=0)".to_string(),
        (true, false) => "enabled but no connected Gmail account with a fresh token (a stale refresh_token fails invalid_grant, amux-cloud 2026-08-16)".to_string(),
        (true, true) => "enabled, a connected Gmail account with a fresh token".to_string(),
    };
    let evidence = json!({
        "class": "fire-alarm-reachability",
        "push": push_state,
        "sms": sms_state,
        "email": email_state,
        "push_sub_count": s.push_sub_count,
        "recent_alerts_24h": s.recent_alerts,
        "recent_zero_delivery_24h": s.recent_zero_delivery,
        "incident": "AMUX-3203: 0 subs + empty phone dropped 5 serious pages \
                     (prod-down, security x2) while 171 cards waited on the owner",
        "fix": "email now reaches the owner with no setup (a connected Gmail \
                account's own inbox). Or subscribe to push from the PWA, or set \
                AMUX_OWNER_PHONE / AMUX_OWNER_EMAIL in ~/.amux/server.env",
    });

    // All channels off is the owner deliberately silencing the alarm. Report it,
    // do not fail his choice.
    if !s.push_enabled && !s.sms_enabled && !s.email_enabled {
        let mut r = InvariantResult::new(ID, Status::Skipped)
            .entity("owner-alert")
            .evidence(evidence);
        r.observed =
            "owner-alert is OFF by config (AMUX_URGENT_PUSH, _SMS and _EMAIL are all 0)".into();
        return vec![r];
    }

    let push_ok = s.push_enabled && s.push_sub_count > 0;
    let sms_ok = s.sms_enabled && s.phone_configured;
    let email_ok = s.email_enabled && s.email_reachable;
    if push_ok || sms_ok || email_ok {
        return vec![InvariantResult::pass(ID)
            .entity("owner-alert")
            .evidence(evidence)];
    }
    // Armed but disconnected: at least one channel is enabled and none can reach a
    // human. This is the incident state, and it is unambiguously broken, not a choice.
    vec![InvariantResult::fail(
        ID,
        "owner-alert reaches a human: >=1 enabled channel with a destination",
        format!(
            "no reachable destination. push: {push_state}; sms: {sms_state}; email: {email_state}"
        ),
    )
    .entity("owner-alert")
    .evidence(evidence)]
}

// ---------------------------------------------------------------------------
// 11. The frustrations.md ledger agrees with the board (AF-191)
// ---------------------------------------------------------------------------

/// One parsed `frustrations.md` entry, joined against its card.
///
/// `card_status` is `None` when the `CARD:` id is not on THIS board — which is
/// not the same as "no card": the entry claims a link and the link resolves to
/// nothing a reader here can open.
#[derive(Debug, Clone)]
pub struct LedgerRow {
    pub line: usize,
    pub card: String,
    /// The first word of `STATUS:` — entries carry qualifiers
    /// ("open (the live deviation is fixed…)") that must not change the class.
    pub file_status: String,
    pub session: String,
    pub title: String,
    pub card_status: Option<String>,
    /// Whether the card is ARCHIVED (AF-246). Carried separately from
    /// `card_status` because an archived card still HAS a status, so the two
    /// are independent axes and folding them loses the alarming one: `done` is
    /// reachable, archived is not.
    pub card_archived: bool,
}

/// `frustrations.md` is a fixed-field file precisely so it can be counted; this
/// is the counter. Entries start at a column-0 `## ` heading AFTER the `---`
/// that closes the header, because the header's own template is indented two
/// spaces on purpose (an instrument that measures itself is the bug that file
/// exists to record). Field lines are column-0 `NAME: value`; the FIRST
/// occurrence wins, so a superseding `NOTE:` paragraph cannot silently rewrite
/// the entry's class.
pub fn parse_frustration_entries(md: &str) -> Vec<(usize, String, String, String, Vec<String>)> {
    let mut out = Vec::new();
    let mut started = false;
    let mut cur: Option<(usize, String, String, String, Vec<String>)> = None;
    for (i, line) in md.lines().enumerate() {
        if !started {
            if line.trim() == "---" {
                started = true;
            }
            continue;
        }
        if let Some(t) = line.strip_prefix("## ") {
            if let Some(e) = cur.take() {
                out.push(e);
            }
            cur = Some((
                i + 1,
                t.trim().to_string(),
                String::new(),
                String::new(),
                Vec::new(),
            ));
            continue;
        }
        let Some(e) = cur.as_mut() else { continue };
        if let Some(v) = line.strip_prefix("STATUS:") {
            if e.2.is_empty() {
                e.2 = v
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
            }
        } else if let Some(v) = line.strip_prefix("SESSION:") {
            if e.3.is_empty() {
                e.3 = v.trim().to_string();
            }
        } else if let Some(v) = line.strip_prefix("CARD:") {
            if e.4.is_empty() {
                e.4 = extract_card_ids(v);
            }
        }
    }
    if let Some(e) = cur.take() {
        out.push(e);
    }
    out
}

/// `AF-191`, `AMUX-3618`, `AC-227` — uppercase-and-hyphen prefix, `-`, digits.
/// Deliberately tolerant of the surrounding prose (`CARD: AF-69 (investigation)`)
/// because the field is free-form and always has been.
fn extract_card_ids(s: &str) -> Vec<String> {
    let b: Vec<char> = s.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        if !b[i].is_ascii_uppercase() {
            i += 1;
            continue;
        }
        if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == '-') {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < b.len() && (b[j].is_ascii_uppercase() || b[j] == '-') {
            j += 1;
        }
        // need at least PREFIX- then a digit
        if j > i + 1 && b[j - 1] == '-' && j < b.len() && b[j].is_ascii_digit() {
            let mut k = j;
            while k < b.len() && b[k].is_ascii_digit() {
                k += 1;
            }
            if k == b.len() || !b[k].is_ascii_alphanumeric() {
                let id: String = b[i..k].iter().collect();
                if !out.contains(&id) {
                    out.push(id);
                }
            }
            i = k;
            continue;
        }
        i = j.max(i + 1);
    }
    out
}

/// Statuses that mean the card is CLOSED. `discarded` counts: a discarded card
/// is a decision that the work will not happen, which is an answer.
pub const CLOSED_CARD_STATUSES: [&str; 3] = ["done", "verified", "discarded"];

/// INCIDENT (AF-191, 2026-08-24): `grep '^STATUS: open' frustrations.md` is that
/// file's OWN documented primary grep — its header says the greps are what make
/// a cluster countable, and the whole argument for the file is that "one
/// frustration is a complaint and a cluster is an argument". It reported 78 open
/// entries. 52 of them had a card that was already `done` or `verified`. The
/// ledger and the board are two independent stores of the same fact and nothing
/// kept them in step, so the view that decides what to fix next was wrong by
/// two thirds — ethos rule 4 (a tag in a store the reader never opens) and rule
/// 1's view/mechanism rule (a view must share the predicate of the mechanism it
/// claims to describe).
///
/// BOTH DIRECTIONS, because they are different failures with different costs:
///
/// - `open` entry, closed card: the file overstates the backlog. Cheap-looking,
///   and it is the one that actually bit — 52 entries of noise around 26 real
///   ones.
/// - `fixed` entry, open card: the file understates it, and this is the
///   PROTOCOL violation AC-227 reports in its own body. Somebody who was not the
///   author marked that entry `fixed` while the card sat in `review`; the author
///   flipped it back and wrote "whoever marked this entry fixed was NOT the
///   author — which is the one thing this protocol is supposed to make
///   impossible". A closed entry over an open card is exactly that fingerprint.
///
/// It does NOT propose reconciling either side automatically. The entries belong
/// to the sessions that hit the friction and closing someone's report on their
/// behalf is ethos rule 8 — and AC-227 is the standing proof that a card reading
/// `done` does not mean the friction is gone. The check names the rows; their
/// authors decide.
pub fn frustration_ledger_agrees_with_board(
    rows: &[LedgerRow],
    source: &str,
) -> Vec<InvariantResult> {
    const ID: &str = "frustrations.ledger_agrees_with_board";
    let closed = |s: &str| CLOSED_CARD_STATUSES.contains(&s);
    let mut stale_open: Vec<&LedgerRow> = Vec::new();
    let mut premature_fixed: Vec<&LedgerRow> = Vec::new();
    let mut archived_open: Vec<&LedgerRow> = Vec::new();
    for r in rows {
        let Some(cs) = r.card_status.as_deref() else {
            continue;
        };
        // ARCHIVED IS ITS OWN STATE, AND IT IS CHECKED FIRST (AF-246, found on
        // the 2026-08-26 drain when AC-354 was validated as STILL LIVE and
        // `amux board status AC-354 todo` answered
        // `{"error":"task is archived; restore it first"}`).
        //
        // This check compared STATUS only, and status is the wrong axis. An
        // archived card is invisible to auto-pickup, rot detection and the
        // verify queue simultaneously — every one of them additionally requires
        // `COALESCE(archived,0)=0` — while still carrying a status this check
        // happily compares. Two ways that went wrong, and the second is why
        // this is a precedence change rather than a new bucket:
        //
        //   archived + `done`  -> landed in `stale_open`, indistinguishable
        //                         from an ordinary done-over-open row, so the
        //                         prescribed remedy ("route it to its session
        //                         to reopen") hits a refusal this check never
        //                         predicted.
        //   archived + `todo`  -> landed NOWHERE. The pair read as AGREEING and
        //                         the entry looked healthy while nothing could
        //                         ever pick the card up. A view that is silent
        //                         about unreachable work is worse than no view,
        //                         because it is trusted and it is read first.
        //
        // THE PREDICATE IS COPIED FROM THE MECHANISM, not re-derived, which is
        // rule 1's own caution about this exact trap: `archived` here is the
        // same `COALESCE(archived,0)=0` that board_drive.rs's pickup queries
        // apply. `owner_type='agent'` is deliberately NOT included — that is
        // auto-pickup's additional narrowing, and a human-owned card is still
        // reachable by a human. Unreachable means unreachable BY ANYONE.
        if r.file_status == "open" && r.card_archived {
            archived_open.push(r);
        } else if r.file_status == "open" && closed(cs) {
            stale_open.push(r);
        } else if r.file_status != "open" && !r.file_status.is_empty() && !closed(cs) {
            premature_fixed.push(r);
        }
    }
    let ev = |v: &[&LedgerRow]| {
        v.iter()
            .map(|r| {
                json!({"line": r.line, "card": r.card, "file_status": r.file_status,
                       "card_status": r.card_status, "session": r.session, "title": r.title})
            })
            .collect::<Vec<_>>()
    };
    if stale_open.is_empty() && premature_fixed.is_empty() && archived_open.is_empty() {
        return vec![
            InvariantResult::pass(ID).evidence(json!({"entries": rows.len(), "source": source}))
        ];
    }
    let ex = |v: &[&LedgerRow]| {
        v.iter()
            .take(4)
            .map(|r| format!("L{}:{}", r.line, r.card))
            .collect::<Vec<_>>()
            .join(", ")
    };
    vec![InvariantResult::fail(
        ID,
        "every frustrations.md entry's STATUS agrees with its CARD's status on this board"
            .to_string(),
        format!(
            "{} entry/entries disagree with their card. {} say STATUS: open over a CLOSED card \
             ({}) — `grep '^STATUS: open'` is the file's own documented primary grep and it \
             overstates the live backlog by that much. {} claim fixed over an OPEN card ({}) — \
             that is the AC-227 fingerprint: an entry closed by somebody who was not its author. \
             Do NOT reconcile either side automatically: the entries belong to the sessions that \
             hit the friction, and a card reading `done` is not proof the friction is gone \
             (AC-227's card was `done` and only its documentation half had shipped). Route each \
             row to its SESSION for sign-off. Ledger read from: {}.",
            stale_open.len() + premature_fixed.len() + archived_open.len(),
            stale_open.len(),
            ex(&stale_open),
            premature_fixed.len(),
            ex(&premature_fixed),
            source,
        ) + &archived_sentence(&archived_open, &ex),
    )
    .evidence(json!({
        "entries": rows.len(),
        "source": source,
        "stale_open": ev(&stale_open),
        "premature_fixed": ev(&premature_fixed),
        "archived_open": ev(&archived_open),
        "archived_open_note": "the card is ARCHIVED, so it is invisible to auto-pickup, rot \
                               detection and the verify queue at once. `amux board status <id> \
                               todo` REFUSES with archived_task_immutable — restore it first.",
    }))]
}

/// The archived clause, appended only when there is one (AF-246).
///
/// Separate from the sentence above rather than interpolated into it, because a
/// zero-count clause reading "0 sit behind an ARCHIVED card ()" is noise on
/// every ordinary failure, and this check already fails routinely for the two
/// status classes. It says the REMEDY differs, since that is the part the
/// prescribed one gets wrong: routing an archived card to its session produces
/// a refusal, not a reopen.
fn archived_sentence(
    archived_open: &[&LedgerRow],
    ex: &impl Fn(&[&LedgerRow]) -> String,
) -> String {
    if archived_open.is_empty() {
        return String::new();
    }
    format!(
        " SEPARATELY, {} open entry/entries sit behind an ARCHIVED card ({}) — a different and \
         worse fact than a closed one. Archived hides a card from auto-pickup, rot detection AND \
         the verify queue at the same time, so the friction is live and no loop can reach it. \
         Do NOT route these to a session to reopen: `amux board status <id> todo` answers \
         `archived_task_immutable`. RESTORE the card first, then decide its status with its \
         author.",
        archived_open.len(),
        ex(archived_open),
    )
}

/// The `AF-191` in `AF-191-1` is not a card id; the prefix is everything before
/// the first `-` that is followed by digits.
fn card_prefix(id: &str) -> &str {
    id.rsplit_once('-').map_or(id, |(p, _)| p)
}

/// INCIDENT (AF-191, same sweep): entries carry a `CARD:` id that does not exist
/// on this board at all. `.claude/rules/frustrations.md` says "Link the card. A
/// frustration without a `CARD:` is a complaint; with one it is a work item
/// someone can pick up." Those entries HAVE the field, so the rule reads
/// satisfied while the link resolves to nothing — the rule-6 shape.
///
/// SPLIT BY PREFIX, and this is the whole design (amux, 2026-08-24, who
/// classified all 13 by hand before suggesting it). The first version failed on
/// every unresolvable id and 12 of 13 were `AEAB-NN` from a lane whose board is
/// a different install entirely. Nobody here can fix those, they arrive again
/// every time an off-board lane appends, and a permanent red for a reason nobody
/// can act on is exactly how the other failures stop being read — ethos rule 1's
/// "a threshold below the baseline is not a detector", one level up.
///
/// So the discriminator is whether THIS INSTANCE MINTS THE PREFIX, read off the
/// board's own ids rather than a hardcoded list, so a new lane's prefix works
/// with no edit here:
///
/// - foreign prefix (`AEAB-`): context. Named in the message and the evidence so
///   it is visible, never a failure.
/// - LOCAL prefix, absent id: a genuine dangling reference, and the case the
///   check exists for. `AMUX-40` reads local and resolvable and is neither — it
///   is a live id on a contributor's own amux whose prefix collides with ours,
///   and it arrived in a commit citing it. amux hit the same class from the
///   other side the same day: a 2026-08-10 entry cites `AMUX-2701`, which here
///   is an unrelated route invariant, and the finding sat correct and untracked
///   for fourteen days because its handle pointed somewhere else.
/// - NO card id at all: a complaint by the rule's own definition. This is also
///   where a STRUCTURE BREAK lands — a `## ` heading committed with no field
///   block turns up here by name instead of being silently dropped from the
///   ledger or misreported as a status disagreement (amux's caution, from the
///   51 minutes main's `checks` job was red for exactly that reason).
///
/// It reports rather than files: filing a local card for someone else's entry
/// decides their report is now this board's work (rule 8).
pub fn frustration_cards_are_reachable(
    rows: &[LedgerRow],
    cardless_lines: &[(usize, String)],
    local_prefixes: &BTreeSet<String>,
    source: &str,
) -> Vec<InvariantResult> {
    frustration_cards_are_reachable_bounded(
        rows,
        cardless_lines,
        local_prefixes,
        &std::collections::BTreeMap::new(),
        source,
    )
}

/// The numeric part of a card id (`AMUX-4685` -> 4685).
fn card_number(id: &str) -> Option<u64> {
    id.rsplit_once('-').and_then(|(_, n)| n.parse().ok())
}

/// AMUX-441. Same check, plus `local_max`: the highest number this board has
/// ever minted per prefix. An id whose prefix we mint but whose number is
/// ABOVE that maximum was never a card here, so it cannot be a dangling handle
/// on this board: it came from another install that shares the prefix (the
/// shared ledger cites 26 such ids). It is context, like a foreign prefix.
/// A prefix missing from `local_max` keeps the old rule.
pub fn frustration_cards_are_reachable_bounded(
    rows: &[LedgerRow],
    cardless_lines: &[(usize, String)],
    local_prefixes: &BTreeSet<String>,
    local_max: &std::collections::BTreeMap<String, u64>,
    source: &str,
) -> Vec<InvariantResult> {
    const ID: &str = "frustrations.cards_are_reachable";
    let mut dangling: Vec<&LedgerRow> = Vec::new();
    let mut foreign: Vec<&LedgerRow> = Vec::new();
    for r in rows.iter().filter(|r| r.card_status.is_none()) {
        let beyond = match (local_max.get(card_prefix(&r.card)), card_number(&r.card)) {
            (Some(max), Some(n)) => n > *max,
            _ => false,
        };
        if local_prefixes.contains(card_prefix(&r.card)) && !beyond {
            dangling.push(r);
        } else {
            foreign.push(r);
        }
    }
    let foreign_ev: Vec<_> = foreign
        .iter()
        .map(|r| json!({"line": r.line, "card": r.card, "session": r.session}))
        .collect();
    let base = json!({
        "entries": rows.len(),
        "source": source,
        "foreign_prefix": foreign_ev,
        "foreign_prefix_note": "another amux install mints these; not actionable here",
    });
    if dangling.is_empty() && cardless_lines.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(base)];
    }
    let mut observed = String::new();
    if !dangling.is_empty() {
        let shown: Vec<String> = dangling
            .iter()
            .take(5)
            .map(|r| format!("L{}:{}", r.line, r.card))
            .collect();
        observed.push_str(&format!(
            "{} entry/entries name a LOCAL-prefix card that is not on this board ({}). The \
             prefix is one this instance mints, so the id reads resolvable and is not — a \
             dangling handle, or a collision with another amux instance that uses the same \
             prefix. Re-file the content under a local id rather than trusting the reference. ",
            dangling.len(),
            shown.join(", "),
        ));
    }
    if !cardless_lines.is_empty() {
        let shown: Vec<String> = cardless_lines
            .iter()
            .take(5)
            .map(|(l, t)| format!("L{l}:{}", &t[..t.len().min(40)]))
            .collect();
        observed.push_str(&format!(
            "{} entry/entries carry NO card id at all ({}) — a complaint by the rule's own \
             definition, and where a broken entry STRUCTURE lands too. ",
            cardless_lines.len(),
            shown.join(", "),
        ));
    }
    if !foreign.is_empty() {
        observed.push_str(&format!(
            "{} further entry/entries name a FOREIGN prefix ({}) — another amux install mints \
             those and nobody here can resolve or fix them, so they are context in the evidence, \
             not a failure. ",
            foreign.len(),
            foreign
                .iter()
                .map(|r| card_prefix(&r.card))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    observed.push_str(&format!("Ledger read from: {source}."));
    vec![InvariantResult::fail(
        ID,
        "every frustrations.md entry carries a card id, and every LOCAL-prefix id resolves on \
         this board"
            .to_string(),
        observed,
    )
    .evidence(json!({
        "entries": rows.len(),
        "source": source,
        "dangling_local": dangling.iter().map(|r| json!({
            "line": r.line, "card": r.card, "session": r.session, "title": r.title
        })).collect::<Vec<_>>(),
        "cardless": cardless_lines.iter().map(|(l, t)| json!({"line": l, "title": t}))
            .collect::<Vec<_>>(),
        "foreign_prefix": foreign_ev,
        "foreign_prefix_note": "another amux install mints these; not actionable here",
    }))]
}

/// The first SYMPTOM line of each entry, normalised, paired with its title.
///
/// AF-434. Titles alone are not enough. `7dbab8f6`'s whole-file overwrite left
/// one entry's HEADING sitting on top of a DIFFERENT entry's body: MR-43's
/// title over AF-195's already-archived symptom, fields and all. That chimera
/// read as a live MR-43 to anyone scanning headings and as a live AF-195 to
/// anyone reading bodies, and it survived a title-keyed sweep because its
/// heading was not in the archive.
///
/// The inverse is equally real, which is why BOTH keys are needed and neither
/// replaces the other: 17 of AF-430's 29 resurrections were the PRE-archive
/// drafts of entries their authors edited before signing off, so their titles
/// matched and their prose did not. Title alone misses the chimera; prose alone
/// misses the revised draft.
///
/// The key is the SYMPTOM's first line rather than the whole body because the
/// body is what gets edited: an entry gains a VERIFIED paragraph, a re-check, a
/// correction. What it opens with is what identifies it.
pub fn frustration_entry_fingerprints(md: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut started = false;
    let mut cur: Option<String> = None;
    let mut done_this = false;
    for line in md.lines() {
        if !started {
            if line.trim() == "---" {
                started = true;
            }
            continue;
        }
        if let Some(t) = line.strip_prefix("## ") {
            cur = Some(t.trim().to_string());
            done_this = false;
            continue;
        }
        if done_this {
            continue;
        }
        let Some(title) = cur.as_ref() else { continue };
        if let Some(v) = line.strip_prefix("SYMPTOM:") {
            let norm: String = v
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(120)
                .collect();
            if !norm.is_empty() {
                out.push((title.clone(), norm));
            }
            done_this = true;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 11c. A retired entry stays retired (AF-430)
// ---------------------------------------------------------------------------

/// No title appears in BOTH `frustrations.md` and `frustrations-archive.md`.
///
/// INCIDENT (AF-430, 2026-08-29 to 2026-09-02). One commit, `7dbab8f6`,
/// overwrote the ledger with a fork's older copy to satisfy the append-only
/// push guard. It re-added 29 headings that had already been archived with a
/// `VALIDATED:` stamp, and deleted 33 that had been appended since. For four
/// days the live file carried 29 retired entries reading `STATUS: open`, and
/// every count run over it overstated the backlog by that much. Twelve were
/// byte-identical to their archived copy; the other seventeen were the
/// PRE-archive drafts of entries their authors had corrected before signing
/// off, so the ledger served older text than the archive held.
///
/// WHY THIS IS A CHECK AND NOT A FOURTH SENTENCE. Three separate places already
/// state the rule: `.claude/rules/frustrations.md` ("grep here first, present
/// means it was retired on purpose"), the archive file's own header, and
/// `scripts/frustrations-archive.py`, which warns when it is asked to archive a
/// title the archive already holds. All three sit on the ARCHIVE path. A
/// resurrection lands on the LEDGER, which nothing was watching, so a
/// whole-file overwrite walked past all three without tripping anything. That
/// is ethos rule 1: the guidance existed and did not reach the moment it was
/// needed.
///
/// The direction matters and is the reason the message says so out loud. A
/// title in both files does NOT mean an entry was lost; the archive exists
/// precisely so a set-difference over the ledger alone cannot read a MOVE as a
/// deletion (creative-dna measured 15 of 15 "lost" entries as archive moves).
/// It means the ledger is serving a copy of something already signed off. The
/// remedy is to delete the LEDGER copy, never to un-archive.
fn trunc(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

pub fn frustration_retired_entries_stay_retired(
    ledger_titles: &[String],
    archive_titles: &[String],
    ledger_prints: &[(String, String)],
    archive_prints: &[(String, String)],
    source: &str,
) -> InvariantResult {
    const ID: &str = "frustrations.retired_entries_stay_retired";
    // Rule 4: an empty side makes the intersection empty and the check pass
    // vacuously, which is exactly the theatre this module forbids. Zero
    // archived entries is a broken read or a broken parse, never a healthy
    // archive, because the archive is append-only and has held entries since
    // 2026-08-06.
    if archive_titles.is_empty() {
        return InvariantResult::unknown(
            ID,
            format!(
                "parsed 0 entries from the archive (ledger read from {source}); with no \
                    archived titles the intersection is empty for the wrong reason"
            ),
        );
    }
    if ledger_titles.is_empty() {
        return InvariantResult::unknown(
            ID,
            format!("parsed 0 entries from the ledger ({source})"),
        );
    }
    let archived: BTreeSet<&str> = archive_titles.iter().map(|s| s.as_str()).collect();
    let both: Vec<&String> = ledger_titles
        .iter()
        .filter(|t| archived.contains(t.as_str()))
        .collect();
    // AF-434, the second key. An entry whose SYMPTOM opens exactly like an
    // archived one, under a title the archive does not have, is a resurrection
    // wearing someone else's heading. Reported separately because the remedy
    // differs: a title match means delete the ledger copy, while a chimera also
    // means a DIFFERENT entry's heading is orphaned and its body may be lost.
    let arch_prints: BTreeSet<&str> = archive_prints.iter().map(|(_, f)| f.as_str()).collect();
    let chimeras: Vec<&(String, String)> = ledger_prints
        .iter()
        .filter(|(t, f)| arch_prints.contains(f.as_str()) && !archived.contains(t.as_str()))
        .collect();
    if both.is_empty() && chimeras.is_empty() {
        return InvariantResult::pass(ID).evidence(json!({
            "ledger_entries": ledger_titles.len(),
            "archive_entries": archive_titles.len(),
            "ledger_fingerprints": ledger_prints.len(),
            "archive_fingerprints": archive_prints.len(),
            "keys": "title and first-SYMPTOM-line; neither alone is sufficient (AF-434)",
            "source": source,
        }));
    }
    // A chimera with no title overlap is its own message: the title-only text
    // below would send the reader to delete a ledger copy whose HEADING belongs
    // to a different, possibly lost, entry.
    if both.is_empty() {
        let ex: Vec<String> = chimeras
            .iter()
            .take(3)
            .map(|(t, f)| {
                format!(
                    "\"{}\" opens like an archived entry: {}…",
                    trunc(t, 60),
                    trunc(f, 70)
                )
            })
            .collect();
        return InvariantResult::fail(
            ID,
            "no frustrations.md entry duplicates an archived one, by title OR by opening \
             SYMPTOM"
                .to_string(),
            format!(
                "{} ledger entry/entries open with the SAME SYMPTOM as an archived entry while \
                 carrying a title the archive does not have ({}). That is a CHIMERA, not an \
                 ordinary resurrection: a whole-file overwrite left one entry's heading on top \
                 of another's body (AF-434, MR-43's title over AF-195's archived body). Two \
                 things are wrong, not one — the archived body is live again under a false \
                 name, AND the entry that owns the heading has lost its own body, which is \
                 probably in neither file. Recover the headed entry from git before deleting \
                 anything. Ledger read from {source}.",
                chimeras.len(),
                ex.join("; "),
            ),
        )
        .evidence(json!({
            "chimeras": chimeras.iter().map(|(t, f)| json!({"title": t, "symptom_opens": f}))
                .collect::<Vec<_>>(),
            "ledger_entries": ledger_titles.len(),
            "archive_entries": archive_titles.len(),
            "source": source,
            "remedy": "recover the headed entry from git history, then delete the archived body",
        }));
    }
    let sample: Vec<String> = both
        .iter()
        .take(4)
        .map(|t| {
            let t = t.as_str();
            if t.len() > 70 {
                format!(
                    "{}…",
                    &t[..t.char_indices().nth(70).map_or(t.len(), |(i, _)| i)]
                )
            } else {
                t.to_string()
            }
        })
        .collect();
    InvariantResult::fail(
        ID,
        "no frustrations.md entry title also appears in frustrations-archive.md".to_string(),
        format!(
            "{} ledger entry/entries are also in the archive, where each carries a VALIDATED \
             stamp naming the session that signed it off ({}). They read as live friction and \
             `grep '^STATUS: open' frustrations.md` counts every one of them. This is a \
             RESURRECTION, not a loss: the archive is where retired entries are supposed to be, \
             so the fix is to delete the LEDGER copy, never to un-archive. Check the archived \
             copy's text first, because it may be a later revision than the ledger's \
             (17 of AF-430's 29 were). Ledger read from {source}.",
            both.len(),
            sample.join("; "),
        ),
    )
    .evidence(json!({
        "resurrected": both.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
        "ledger_entries": ledger_titles.len(),
        "archive_entries": archive_titles.len(),
        "source": source,
        "remedy": "delete the frustrations.md copy; the archive copy is the signed-off one",
    }))
}

// ---------------------------------------------------------------------------
// Negative controls (AMUX-2624). Each proves the check DETECTS the real bug.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod negative_controls {
    use super::*;

    /// AF-1826: com.amux.amuxhelper-poll ran a 6-week-old copy of its script.
    #[test]
    fn a_launchd_job_on_a_stale_checkout_fails_and_one_catching_up_does_not() {
        let p = |job: &str, verdict: &str, behind: Option<i64>| LaunchdProgram {
            job: job.into(), path: format!("/x/{job}.sh"), verdict: verdict.into(), behind_s: behind };
        let r = host_launchd_jobs_run_main(Some(&[p("com.amux.a", "matches", None), p("com.amux.b", "catching_up", Some(300))]));
        assert_eq!((r.len(), r[0].status), (1, Status::Pass), "{r:?}");
        let r = host_launchd_jobs_run_main(Some(&[p("com.amux.a", "matches", None), p("com.amux.amuxhelper-poll", "stale", Some(3_600_000))]));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].status, Status::Fail);
        assert!(r[0].observed.contains("com.amux.amuxhelper-poll") && r[0].observed.contains("activation-source"), "{}", r[0].observed);
        assert_eq!(host_launchd_jobs_run_main(None)[0].status, Status::Unknown);
    }
    use crate::invariants::Status;

    // -- AF-191: the frustrations ledger vs the board -----------------------

    fn lrow(line: usize, card: &str, file_status: &str, card_status: Option<&str>) -> LedgerRow {
        LedgerRow {
            line,
            card: card.into(),
            file_status: file_status.into(),
            session: "amux-cloud".into(),
            title: "t".into(),
            card_status: card_status.map(str::to_string),
            card_archived: false,
        }
    }

    /// Same row, ARCHIVED (AF-246).
    fn lrow_archived(
        line: usize,
        card: &str,
        file_status: &str,
        card_status: Option<&str>,
    ) -> LedgerRow {
        LedgerRow {
            card_archived: true,
            ..lrow(line, card, file_status, card_status)
        }
    }

    /// AF-191 rebuilt from the sweep's own artifact: an entry reading
    /// `STATUS: open` over a `done` card is the state that made
    /// `grep '^STATUS: open'` report 78 when 26 were live, and the INVERSE —
    /// a `fixed` entry over a card still in `review` — is the AC-227
    /// fingerprint of somebody who was not the author closing the report.
    /// Both must go red; agreement must pass, or the check is the permanent
    /// red that trains skimming.
    #[test]
    fn a_ledger_entry_that_disagrees_with_its_card_is_detected_in_both_directions() {
        let agree = vec![
            lrow(10, "AF-1", "open", Some("doing")),
            lrow(20, "AF-2", "fixed", Some("verified")),
            lrow(30, "AF-3", "fixed", Some("discarded")),
        ];
        let ok = frustration_ledger_agrees_with_board(&agree, "worktree");
        assert_eq!(ok[0].status, Status::Pass, "{ok:?}");

        let stale = vec![lrow(47, "AC-227", "open", Some("done"))];
        let r = frustration_ledger_agrees_with_board(&stale, "worktree");
        assert_eq!(r[0].status, Status::Fail);
        assert!(
            r[0].observed.contains("L47:AC-227"),
            "names the row: {}",
            r[0].observed
        );
        assert!(
            r[0].observed.contains("primary grep"),
            "names WHY it matters: {}",
            r[0].observed
        );

        let premature = vec![lrow(99, "AC-227", "fixed", Some("review"))];
        let r2 = frustration_ledger_agrees_with_board(&premature, "worktree");
        assert_eq!(r2[0].status, Status::Fail);
        assert!(
            r2[0].observed.contains("AC-227 fingerprint"),
            "{}",
            r2[0].observed
        );
        assert!(
            r2[0].observed.contains("Do NOT reconcile"),
            "carries the rule-8 caution: {}",
            r2[0].observed
        );
        // A qualifier on STATUS must not change the class: the file really does
        // carry "open (the live deviation is fixed; the hazard is not)".
        let qualified = vec![lrow(1514, "AEAB-12", "open", Some("done"))];
        assert_eq!(
            frustration_ledger_agrees_with_board(&qualified, "worktree")[0].status,
            Status::Fail
        );
        // An unresolvable card belongs to the OTHER check, not this one.
        let absent = vec![lrow(2995, "AMUX-40", "fixed", None)];
        assert_eq!(
            frustration_ledger_agrees_with_board(&absent, "worktree")[0].status,
            Status::Pass,
            "an absent card is cards_are_reachable's finding, not a status disagreement"
        );
    }

    /// AF-246: an ARCHIVED card behind a live entry is its own state.
    ///
    /// Rebuilt from the incident's own artifact rather than a convenient case.
    /// AC-354 was validated as STILL LIVE on the 2026-08-26 drain and
    /// `amux board status AC-354 todo` answered `archived_task_immutable`.
    ///
    /// THE `todo` CELL IS THE LOAD-BEARING ONE and it is why this had to change
    /// the existing check rather than sit beside it: an archived card whose
    /// status reads `todo` matches NEITHER status class, so before this the
    /// pair read as AGREEING — a green row over work no loop can reach. A
    /// sibling invariant would have left that green exactly where a reader
    /// looks first.
    #[test]
    fn an_archived_card_behind_a_live_entry_is_reported_as_its_own_state() {
        // THE NASTY CELL: archived + `todo`. Agrees on status, unreachable in
        // fact. This is the one that was silently green.
        let todo_archived = vec![lrow_archived(100, "AC-354", "open", Some("todo"))];
        let r = frustration_ledger_agrees_with_board(&todo_archived, "worktree");
        assert_eq!(
            r[0].status,
            Status::Fail,
            "archived+todo agrees on STATUS and is unreachable in fact; it must not read green"
        );
        assert!(
            r[0].observed.contains("ARCHIVED"),
            "the message must name the state, not fold it into a status disagreement: {}",
            r[0].observed
        );
        assert!(
            r[0].observed.contains("archived_task_immutable"),
            "it must say the prescribed remedy REFUSES, or a reader routes it to a session and \
             gets an error the check never predicted: {}",
            r[0].observed
        );
        assert_eq!(
            r[0].evidence["archived_open"].as_array().map(Vec::len),
            Some(1)
        );

        // Archived + a CLOSED status used to land in `stale_open`, where it is
        // indistinguishable from an ordinary done-over-open row. Archived wins.
        let done_archived = vec![lrow_archived(101, "AC-355", "open", Some("done"))];
        let r2 = frustration_ledger_agrees_with_board(&done_archived, "worktree");
        assert_eq!(r2[0].status, Status::Fail);
        assert_eq!(
            r2[0].evidence["stale_open"].as_array().map(Vec::len),
            Some(0),
            "an archived card must NOT be filed as an ordinary stale_open row — the remedies differ"
        );
        assert_eq!(
            r2[0].evidence["archived_open"].as_array().map(Vec::len),
            Some(1)
        );

        // NEGATIVE CONTROL 1 — an archived card behind a CLOSED entry is fine.
        // The work is done and the card is put away; flagging it would make this
        // fire on every properly-retired entry, which is the "threshold below
        // the baseline" failure (a check that fires constantly stops being read).
        let done_over_archived = vec![lrow_archived(102, "AC-356", "fixed", Some("done"))];
        assert_eq!(
            frustration_ledger_agrees_with_board(&done_over_archived, "worktree")[0].status,
            Status::Pass,
            "retiring an entry and archiving its card is the NORMAL end state"
        );

        // NEGATIVE CONTROL 2 — the same rows UNARCHIVED must behave exactly as
        // before, or this fix has quietly widened the check. Without this cell,
        // a build that flagged every open entry would pass everything above.
        let live_todo = vec![lrow(100, "AC-354", "open", Some("todo"))];
        assert_eq!(
            frustration_ledger_agrees_with_board(&live_todo, "worktree")[0].status,
            Status::Pass,
            "open entry over a live todo card is agreement; archived is what changed"
        );
        let live_done = vec![lrow(101, "AC-355", "open", Some("done"))];
        let r3 = frustration_ledger_agrees_with_board(&live_done, "worktree");
        assert_eq!(r3[0].status, Status::Fail);
        assert_eq!(
            r3[0].evidence["stale_open"].as_array().map(Vec::len),
            Some(1),
            "a LIVE done card behind an open entry is still an ordinary stale_open row"
        );

        // The archived clause must be ABSENT when there is nothing archived, or
        // every ordinary failure carries a "0 sit behind an ARCHIVED card ()"
        // clause and the signal is diluted on the rows that fire most often.
        assert!(!r3[0].observed.contains("ARCHIVED"), "{}", r3[0].observed);
    }

    /// AMUX-441: a local prefix with a number above anything this board ever
    /// minted is another install's id, context rather than a dangling handle.
    #[test]
    fn a_local_prefix_id_beyond_the_boards_maximum_is_context() {
        let local: BTreeSet<String> = ["AMUX"].iter().map(|s| s.to_string()).collect();
        let max: std::collections::BTreeMap<String, u64> =
            [("AMUX".to_string(), 600u64)].into_iter().collect();
        let other = vec![lrow(2983, "AMUX-4685", "open", None)];
        let r = frustration_cards_are_reachable_bounded(&other, &[], &local, &max, "worktree");
        assert_eq!(r[0].status, Status::Pass, "{:?}", r[0].observed);
        assert_eq!(r[0].evidence["foreign_prefix"].as_array().map(Vec::len), Some(1));
        // At or below the maximum and absent: still a dangling handle.
        let gone = vec![lrow(10, "AMUX-40", "fixed", None)];
        let r = frustration_cards_are_reachable_bounded(&gone, &[], &local, &max, "worktree");
        assert_eq!(r[0].status, Status::Fail);
    }

    /// AF-191, in the shape amux's hand classification produced: an id whose
    /// prefix THIS instance mints and which is absent is a dangling reference
    /// and must go RED (`AMUX-40` reads local and resolvable and is neither —
    /// it is a colliding id on a contributor's own amux). An id whose prefix is
    /// minted somewhere else (`AEAB-`) is context: 12 of the 13 were that, and
    /// failing on them is a permanent red nobody here can act on, which is how
    /// the rest of the failures stop being read.
    #[test]
    fn only_a_local_prefix_that_is_absent_is_a_dangling_reference() {
        let local: BTreeSet<String> = ["AF", "AMUX", "AC"].iter().map(|s| s.to_string()).collect();
        let ok = vec![lrow(10, "AF-1", "open", Some("todo"))];
        assert_eq!(
            frustration_cards_are_reachable(&ok, &[], &local, "worktree")[0].status,
            Status::Pass
        );

        // Foreign prefix ONLY: context, not a failure — but still NAMED.
        let foreign = vec![
            lrow(2180, "AEAB-47", "open", None),
            lrow(2225, "AEAB-49", "open", None),
        ];
        let rf = frustration_cards_are_reachable(&foreign, &[], &local, "worktree");
        assert_eq!(rf[0].status, Status::Pass, "{:?}", rf[0].observed);
        assert_eq!(
            rf[0].evidence["foreign_prefix"].as_array().map(Vec::len),
            Some(2),
            "a foreign-prefix entry must still be visible in the evidence"
        );

        // A LOCAL prefix that is absent IS the failure, and the foreign ones
        // ride along as context in the same message.
        let mixed = vec![
            lrow(2180, "AEAB-47", "open", None),
            lrow(2995, "AMUX-40", "fixed", None),
        ];
        let r = frustration_cards_are_reachable(&mixed, &[], &local, "worktree");
        assert_eq!(r[0].status, Status::Fail);
        assert!(
            r[0].observed.contains("AMUX-40"),
            "names the dangling id: {}",
            r[0].observed
        );
        assert!(
            r[0].observed.contains("1 entry"),
            "counts the dangling: {}",
            r[0].observed
        );
        assert!(
            r[0].observed.contains("AEAB"),
            "keeps foreign as context: {}",
            r[0].observed
        );
        assert!(
            !r[0].observed.contains("2 entry/entries name a LOCAL"),
            "a foreign id must not be counted as dangling: {}",
            r[0].observed
        );
    }

    /// amux's caution, 2026-08-24: main's `checks` job was red for 51 minutes
    /// because a `## ` heading was committed with no field block, and a ledger
    /// check that inherits the same parser would report a structure break as a
    /// ledger DISAGREEMENT and send the next reader after the wrong thing.
    /// A card-less entry gets its own named condition instead — which is also
    /// what the rule already says ("a frustration without a CARD is a
    /// complaint").
    #[test]
    fn an_entry_with_no_card_is_named_as_a_complaint_not_a_disagreement() {
        let local: BTreeSet<String> = ["AF"].iter().map(|s| s.to_string()).collect();
        let r = frustration_cards_are_reachable(
            &[],
            &[(1200, "a heading with no field block".to_string())],
            &local,
            "worktree",
        );
        assert_eq!(r[0].status, Status::Fail);
        assert!(r[0].observed.contains("NO card id"), "{}", r[0].observed);
        assert!(
            r[0].observed.contains("L1200"),
            "names the line: {}",
            r[0].observed
        );
        // And it must NOT be reported by the status check, which is the whole
        // point of separating them.
        let agree = frustration_ledger_agrees_with_board(&[], "worktree");
        assert_eq!(agree[0].status, Status::Pass);
    }

    /// The parser is the load-bearing half: if it silently reads zero entries
    /// BOTH checks pass and the instrument is the theatre it exists to prevent.
    /// So it is pinned against the real file's shape — the two-space-indented
    /// template inside the header must NOT count (the header says so in as many
    /// words), a superseding NOTE must not rewrite the entry's STATUS, and a
    /// `CARD:` field with prose around the id must still yield the id.
    #[test]
    fn the_ledger_parser_skips_the_header_template_and_takes_the_first_field() {
        let md = concat!(
            "# amux frustrations\n\n",
            // A COLUMN-0 heading in the header — the real file has one
            // ("## Format — fixed fields so this greps"). Only the `---` guard
            // keeps it out; the column-0 rule cannot.
            "## Format — fixed fields so this greps\n",
            "STATUS: not-an-entry\n",
            "CARD: AF-0\n\n",
            "```\n",
            "  ## <one-line title>\n",
            "  STATUS: <open|fixed>\n",
            "  CARD: <ID>\n",
            "```\n\n",
            "---\n",
            "## first real entry\n",
            // Indented, and BEFORE the real STATUS, so only the column-0 rule
            // can keep it from winning the first-field-wins race.
            "  ## an indented heading inside an entry body is not a new entry\n",
            "  STATUS: fixed\n",
            "STATUS: open\n",
            "SESSION: amux-cloud\n",
            "CARD: AC-297 helps with this\n",
            "SYMPTOM: x\n\n",
            "NOTE: superseded\n",
            "STATUS: fixed\n\n",
            "## second real entry\n",
            "STATUS: open (the live deviation is fixed; the hazard is not)\n",
            "SESSION: amux\n",
            "CARD: AF-114, AF-115 and AMUX-40\n",
        );
        let es = parse_frustration_entries(md);
        assert_eq!(
            es.len(),
            2,
            "nothing before the `---` and no indented heading may parse as an entry: {es:?}"
        );
        assert_eq!(es[0].1, "first real entry");
        assert_eq!(
            es[0].2, "open",
            "the first COLUMN-0 STATUS wins — not an indented one in the body, not the \
             superseding NOTE's"
        );
        assert_eq!(es[0].4, vec!["AC-297".to_string()]);
        assert_eq!(es[1].2, "open", "a qualifier must not change the class");
        assert_eq!(
            es[1].4,
            vec![
                "AF-114".to_string(),
                "AF-115".to_string(),
                "AMUX-40".to_string()
            ]
        );
    }

    /// The parser runs against the REAL file in-tree, so a format change that
    /// silently zeroes it fails here rather than turning both checks green.
    /// Bounds only — the count moves every time anyone appends.
    #[test]
    fn the_real_frustrations_file_still_parses() {
        const MD: &str = include_str!("../../../../frustrations.md");
        let es = parse_frustration_entries(MD);
        assert!(
            es.len() > 40,
            "parsed only {} entries from the real file",
            es.len()
        );
        // A lane whose board is off (or an isolated one) has no card to link and
        // says so: `CARD: none (<why>)`. That is an accounted-for entry, so the
        // 90% bound counts it; 52 such entries took ids alone to 441 of 495 and
        // reddened rust on main (2026-12-20). The id floor below still fails a
        // format change that stops ids being extracted.
        let with_ids = es.iter().filter(|e| !e.4.is_empty()).count();
        let declared_none = {
            let mut n = 0usize;
            let (mut started, mut in_entry, mut seen_card) = (false, false, false);
            for line in MD.lines() {
                if !started {
                    started = line.trim() == "---";
                    continue;
                }
                if line.starts_with("## ") {
                    (in_entry, seen_card) = (true, false);
                } else if in_entry && !seen_card {
                    if let Some(v) = line.strip_prefix("CARD:") {
                        seen_card = true;
                        if extract_card_ids(v).is_empty()
                            && v.trim_start().to_ascii_lowercase().starts_with("none")
                        {
                            n += 1;
                        }
                    }
                }
            }
            n
        };
        assert!(
            (with_ids + declared_none) * 10 >= es.len() * 9,
            "at least 90% of entries must name a card id or declare `CARD: none (<why>)`; \
             got {with_ids} with ids and {declared_none} declared none of {}",
            es.len()
        );
        assert!(
            with_ids * 2 >= es.len(),
            "card-id extraction must still find ids in most entries; got {with_ids} of {}",
            es.len()
        );
        assert!(
            es.iter()
                .all(|e| e.2 == "open" || e.2 == "fixed" || e.2 == "half-fixed"),
            "unexpected STATUS values: {:?}",
            es.iter().map(|e| &e.2).collect::<BTreeSet<_>>()
        );
    }

    // -- AF-430: a retired entry stays retired ---------------------------

    fn ttl(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The positive control, rebuilt from the incident: `7dbab8f6` put 29
    /// already-archived headings back into the ledger. The check must FAIL on
    /// exactly that, and its message must send the reader at the ledger copy,
    /// because the opposite reading (the entry was lost, restore it) is the
    /// mistake the archive exists to prevent.
    #[test]
    fn detects_an_archived_entry_resurrected_into_the_ledger() {
        let led = ttl(&[
            "a live one",
            "amux-launched browser does not survive a server self-adopt",
        ]);
        let arc = ttl(&[
            "amux-launched browser does not survive a server self-adopt",
            "another",
        ]);
        let r = frustration_retired_entries_stay_retired(&led, &arc, &[], &[], "worktree");
        assert_eq!(r.status, Status::Fail, "{}", r.observed);
        let obs = &r.observed;
        assert!(obs.contains("1 ledger entry"), "{obs}");
        assert!(
            obs.contains("delete the LEDGER copy"),
            "remedy must name the side to delete: {obs}"
        );
        assert!(
            obs.contains("RESURRECTION"),
            "must say which direction this is: {obs}"
        );
    }

    /// The control that matters. A checker that fires on every ledger is worth
    /// nothing, and the honest ledger is the far more common state.
    #[test]
    fn a_ledger_sharing_no_title_with_the_archive_passes() {
        let r = frustration_retired_entries_stay_retired(
            &ttl(&["one", "two"]),
            &ttl(&["three", "four"]),
            &[],
            &[],
            "worktree",
        );
        assert_eq!(r.status, Status::Pass, "{}", r.observed);
    }

    /// Rule 4. An empty archive makes the intersection empty, so the check
    /// would PASS while measuring nothing. That is the shape this module
    /// forbids, and `unknown` is the only honest answer.
    #[test]
    fn an_empty_archive_is_unknown_not_a_pass() {
        let r = frustration_retired_entries_stay_retired(&ttl(&["one"]), &[], &[], &[], "worktree");
        assert_eq!(r.status, Status::Unknown, "{}", r.observed);
        assert!(
            r.observed.contains("for the wrong reason"),
            "{}",
            r.observed
        );
        let r2 = frustration_retired_entries_stay_retired(&[], &ttl(&["one"]), &[], &[], "HEAD");
        assert_eq!(r2.status, Status::Unknown);
    }

    fn fp(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    /// AF-434's specimen, rebuilt: MR-43's heading sitting on AF-195's already
    /// archived body. Title-keyed detection CANNOT see this, which is the whole
    /// reason the second key exists, so the cell asserts the title key is blind
    /// AND the fingerprint key is not.
    #[test]
    fn detects_a_chimera_whose_heading_is_not_in_the_archive() {
        let led = ttl(&["A main lane with no $AMUX_SESSION in its env"]);
        let arc = ttl(&["A green test suite EXPIRES through the shared index"]);
        // The control first: on titles alone this pair is clean.
        assert_eq!(
            frustration_retired_entries_stay_retired(&led, &arc, &[], &[], "worktree").status,
            Status::Pass,
            "the title key must be BLIND here, or this cell proves nothing"
        );
        let lp = fp(&[(
            "A main lane with no $AMUX_SESSION in its env",
            "I ran cargo test -p amux-server --test board_api: 37 passed",
        )]);
        let ap = fp(&[(
            "A green test suite EXPIRES through the shared index",
            "I ran cargo test -p amux-server --test board_api: 37 passed",
        )]);
        let r = frustration_retired_entries_stay_retired(&led, &arc, &lp, &ap, "worktree");
        assert_eq!(r.status, Status::Fail, "{}", r.observed);
        assert!(r.observed.contains("CHIMERA"), "{}", r.observed);
        assert!(
            r.observed.contains("lost its own body"),
            "the remedy must name BOTH halves: {}",
            r.observed
        );
    }

    /// The control for the second key. Two entries that merely share a subject
    /// must not collide; only an identical opening SYMPTOM counts.
    #[test]
    fn different_symptoms_under_different_titles_are_not_a_chimera() {
        let r = frustration_retired_entries_stay_retired(
            &ttl(&["live one"]),
            &ttl(&["retired one"]),
            &fp(&[("live one", "the board refused a PATCH and dropped the desc")]),
            &fp(&[(
                "retired one",
                "the guard named a peer it could not identify",
            )]),
            "worktree",
        );
        assert_eq!(r.status, Status::Pass, "{}", r.observed);
    }

    /// The fingerprint parser on the real file: it must actually find symptoms,
    /// or the second key is an empty set that can never match.
    #[test]
    fn the_fingerprint_parser_finds_a_symptom_for_almost_every_entry() {
        const LED: &str = include_str!("../../../../frustrations.md");
        let n_entries = parse_frustration_entries(LED).len();
        let prints = frustration_entry_fingerprints(LED);
        assert!(n_entries > 20, "only {n_entries} entries parsed");
        assert!(
            prints.len() * 10 >= n_entries * 9,
            "only {} of {n_entries} entries yielded a SYMPTOM fingerprint",
            prints.len()
        );
        // CHARS, not BYTES. `frustration_entry_fingerprints` truncates with
        // `.chars().take(120)`, so a fingerprint is bounded at 120 CHARACTERS
        // and `len()` measures UTF-8 bytes — the assertion could not be
        // satisfied by the code that produces it (AF-551).
        //
        // It took a real entry to expose: amux-testing-e2e logged the Codex
        // footer bug, whose SYMPTOM has to contain the middle dot the
        // recognizer mis-parsed (`model · path · Main [default]`). Two bytes
        // for one char, 120 chars, 122 bytes, red. You cannot report a
        // character-rendering bug without writing the character, so this was a
        // gate with no truthful path through it (ethos rule 3) — and it
        // punished the most precise possible bug report.
        let over: Vec<&str> = prints
            .iter()
            .filter(|(_, f)| f.chars().count() > 120 || f.contains("  "))
            .map(|(t, _)| t.as_str())
            .collect();
        assert!(
            over.is_empty(),
            "{} fingerprint(s) not normalised or over 120 chars: {over:?}",
            over.len()
        );
    }

    /// AF-551. The bound is on CHARACTERS and the old assertion measured
    /// BYTES, so any non-ASCII symptom failed a check its own producer could
    /// not pass. A frustration about a character-rendering bug must contain the
    /// character; this pins that it can.
    #[test]
    fn a_non_ascii_symptom_still_fits_the_fingerprint_bound() {
        // 120 middle dots: the maximum the truncator emits, at 2 bytes each.
        let dots = "\u{b7} ".repeat(200);
        let md = format!("---\n\n## a title\nSYMPTOM: {dots}\n");
        let prints = frustration_entry_fingerprints(&md);
        assert_eq!(prints.len(), 1, "the entry must yield a fingerprint");
        let f = &prints[0].1;
        assert!(
            f.chars().count() <= 120,
            "the producer bounds CHARS: {} chars",
            f.chars().count()
        );
        assert!(
            f.len() > 120,
            "and this specimen must exceed 120 BYTES, or it cannot catch the \
             regression: {} bytes",
            f.len()
        );
    }

    /// The live pair, which is the cell that would have caught AF-430 four days
    /// earlier than a human did. It reads both real files rather than a
    /// fixture, because a fixture cannot go stale and the ledger can.
    #[test]
    fn the_real_ledger_holds_nothing_the_real_archive_has_already_retired() {
        const LED: &str = include_str!("../../../../frustrations.md");
        const ARC: &str = include_str!("../../../../frustrations-archive.md");
        let lt: Vec<String> = parse_frustration_entries(LED)
            .into_iter()
            .map(|e| e.1)
            .collect();
        let at: Vec<String> = parse_frustration_entries(ARC)
            .into_iter()
            .map(|e| e.1)
            .collect();
        assert!(at.len() > 20, "archive parsed only {} entries", at.len());
        let lp = frustration_entry_fingerprints(LED);
        let ap = frustration_entry_fingerprints(ARC);
        assert!(
            ap.len() > 20,
            "archive yielded only {} fingerprints",
            ap.len()
        );
        let r = frustration_retired_entries_stay_retired(&lt, &at, &lp, &ap, "baked-at-build");
        assert_eq!(r.status, Status::Pass, "{}", r.observed);
    }

    /// AMUX-3203, rebuilt from the incident artifact: both channels ENABLED with
    /// no destination (0 subs, empty phone) is the disconnected fire alarm that
    /// dropped five serious pages while reading healthy. The check must FAIL on
    /// that exact state and clear the moment ANY single destination appears; both
    /// channels OFF is the owner's deliberate silence and must be Skipped, not
    /// Failed (ethos rule 8).
    #[test]
    fn detects_the_fire_alarm_with_no_destination() {
        // The incident state: every channel armed, none with a destination.
        let incident = AlertChannelState {
            push_enabled: true,
            push_sub_count: 0,
            sms_enabled: true,
            phone_configured: false,
            email_enabled: true,
            email_reachable: false,
            recent_alerts: 5,
            recent_zero_delivery: 5,
        };
        let r = alert_channel_can_deliver(&incident);
        assert_eq!(r.len(), 1);
        assert_eq!(
            r[0].status,
            Status::Fail,
            "disconnected alarm must fail: {:?}",
            r[0]
        );
        assert!(
            r[0].observed.contains("no reachable destination"),
            "{:?}",
            r[0]
        );

        // A push subscription alone clears it.
        let with_push = AlertChannelState {
            push_sub_count: 1,
            ..incident.clone()
        };
        assert_eq!(
            alert_channel_can_deliver(&with_push)[0].status,
            Status::Pass
        );

        // A phone alone clears it.
        let with_phone = AlertChannelState {
            phone_configured: true,
            ..incident.clone()
        };
        assert_eq!(
            alert_channel_can_deliver(&with_phone)[0].status,
            Status::Pass
        );

        // Email alone clears it — the no-setup destination (AMUX-3203). This is
        // the case that goes green on the real machine, where a Gmail account is
        // connected but push has 0 subs and no phone is set.
        let with_email = AlertChannelState {
            email_reachable: true,
            ..incident.clone()
        };
        assert_eq!(
            alert_channel_can_deliver(&with_email)[0].status,
            Status::Pass,
            "a connected Gmail account is a reachable destination"
        );

        // One channel enabled+reachable, the OTHERS disabled, still passes.
        let push_only = AlertChannelState {
            push_enabled: true,
            push_sub_count: 2,
            sms_enabled: false,
            phone_configured: false,
            email_enabled: false,
            email_reachable: false,
            recent_alerts: 0,
            recent_zero_delivery: 0,
        };
        assert_eq!(
            alert_channel_can_deliver(&push_only)[0].status,
            Status::Pass
        );

        // Reachable destinations behind DISABLED channels do not count: with ALL
        // three channels off the alarm is silenced by choice -> Skipped, never a
        // cheerful Pass.
        let all_off = AlertChannelState {
            push_enabled: false,
            push_sub_count: 5,
            sms_enabled: false,
            phone_configured: true,
            email_enabled: false,
            email_reachable: true,
            recent_alerts: 0,
            recent_zero_delivery: 0,
        };
        assert_eq!(
            alert_channel_can_deliver(&all_off)[0].status,
            Status::Skipped,
            "all channels off is the owner's choice, reported not failed"
        );
    }

    /// AMUX-3153, rebuilt from the incident artifact: ollama's adapter builds
    /// `codex` (and advertises hooks), but the server launch arm still emits
    /// `ollama` (a bare REPL). The check must FAIL naming ollama; the post-fix
    /// row (launch `codex`) and a provider with NO adapter (iterm2) must PASS. A
    /// check that could not fail on this row is theatre — it is the exact shape
    /// the incident report certified.
    #[test]
    fn detects_the_launcher_that_diverged_from_its_adapter() {
        let rows = vec![
            // the pre-fix incident: launcher on the bare REPL, adapter on codex.
            ProviderLaunch {
                provider: "ollama".into(),
                launch_binary: "ollama".into(),
                adapter_binary: Some("codex".into()),
                adapter_hooked: true,
            },
            // post-fix: launcher and adapter agree.
            ProviderLaunch {
                provider: "codex".into(),
                launch_binary: "codex".into(),
                adapter_binary: Some("codex".into()),
                adapter_hooked: true,
            },
            // no adapter (iterm2): a gap to close, not a contradiction — passes.
            ProviderLaunch {
                provider: "iterm2".into(),
                launch_binary: "claude".into(),
                adapter_binary: None,
                adapter_hooked: false,
            },
        ];
        let rs = launch_matches_adapter(&rows);
        let failed: Vec<&str> = rs
            .iter()
            .filter(|r| r.status == Status::Fail)
            .map(|r| r.entity_key.as_str())
            .collect();
        assert_eq!(
            failed,
            vec!["ollama"],
            "only the launcher that diverged from its adapter fails; agree/no-adapter pass"
        );
        // The failure must name the capability the divergence makes untrue, so
        // the reader is not sent to re-derive why a bare REPL is wrong.
        let f = rs.iter().find(|r| r.status == Status::Fail).unwrap();
        assert!(
            f.observed.contains("hooks=true"),
            "must name the lied capability: {}",
            f.observed
        );
    }

    /// AMUX-3148: several distinct cardable prompts with zero cards must FAIL;
    /// healthy, low-volume, and exact-retry-only lanes must PASS. A fast burst
    /// of different commands is still work—the model, not a timer, relates it.
    #[test]
    fn detects_a_lane_whose_prompts_never_reach_the_board() {
        let stats = vec![
            // amux's real shape: 22 prompts over hours, 0 cards.
            SessionPromptStats {
                session: "amux".into(),
                cardable: 12,
                carded: 0,
                distinct_cardable: 12,
                span_s: 7200,
            },
            // healthy: cards its prompts.
            SessionPromptStats {
                session: "amux-homepage".into(),
                cardable: 3,
                carded: 3,
                distinct_cardable: 3,
                span_s: 1800,
            },
            // one card is enough to prove the pipeline works for the lane.
            SessionPromptStats {
                session: "tailspin".into(),
                cardable: 6,
                carded: 2,
                distinct_cardable: 6,
                span_s: 3600,
            },
            // low volume: below the floor, not judged as an outage.
            SessionPromptStats {
                session: "quiet".into(),
                cardable: 2,
                carded: 0,
                distinct_cardable: 2,
                span_s: 600,
            },
            // Four exact retries are one distinct body: 0 cards stays below the incident floor.
            SessionPromptStats {
                session: "retry-only".into(),
                cardable: 4,
                carded: 0,
                distinct_cardable: 1,
                span_s: 30,
            },
            // Four different commands sent just as fast are not discarded by a timer.
            SessionPromptStats {
                session: "rapid-distinct".into(),
                cardable: 4,
                carded: 0,
                distinct_cardable: 4,
                span_s: 30,
            },
        ];
        let rs = user_prompts_produce_cards(&stats, 3);
        let failed: Vec<&str> = rs
            .iter()
            .filter(|r| r.status == Status::Fail)
            .map(|r| r.entity_key.as_str())
            .collect();
        assert_eq!(
            failed,
            vec!["amux", "rapid-distinct"],
            "distinct prompts fail at any cadence; healthy/low-volume/exact-retry-only lanes pass"
        );
    }

    /// The build-epoch lookback must EXCLUDE a prior build's residue — the exact
    /// false positive that fired on six healthy lanes (2026-08-15). A build up
    /// only 10min looks back only 10min, so residue at 1-2h ago (older than the
    /// build) is out of window and cannot cry wolf; a long-lived build is capped
    /// at the ceiling so its memory stays recent, not all-time.
    #[test]
    fn build_epoch_lookback_excludes_a_prior_builds_residue() {
        let ceiling = 6 * 3600;
        // Fresh build (10min up): look back only 10min. Residue 90min old is
        // OUTSIDE this, so the check never sees it — the false positive is gone.
        assert_eq!(capture_lookback_s(600, ceiling), 600);
        assert!(
            capture_lookback_s(600, ceiling) < 90 * 60,
            "90min-old residue is out of a 10min-old build's window"
        );
        // Long-lived build: capped at the ceiling, not unbounded all-time memory.
        assert_eq!(capture_lookback_s(50_000, ceiling), ceiling);
        // Just booted: empty window (no evidence yet) — pass, never a fire.
        assert_eq!(capture_lookback_s(0, ceiling), 0);
        // A negative/garbage ceiling can never produce a negative lookback.
        assert_eq!(capture_lookback_s(600, -1), 0);
    }

    /// CORPUS IS THE LIVE FLEET on 2026-08-10, not a fixture: two shared
    /// conversations among 101 lanes, one of them held by two RUNNING lanes.
    #[test]
    fn two_lanes_on_one_conversation_is_a_failure_naming_both() {
        let pairs: Vec<(String, String)> = vec![
            (
                "mixpeek-general".into(),
                "f035d084-b362-404f-8cd3-d5ae76d17c28".into(),
            ),
            (
                "mixpeek-frustrations".into(),
                "f035d084-b362-404f-8cd3-d5ae76d17c28".into(),
            ),
            (
                "ts-gke".into(),
                "a2f88163-1111-2222-3333-444444444444".into(),
            ),
            (
                "ts-troubleshooting".into(),
                "a2f88163-1111-2222-3333-444444444444".into(),
            ),
            ("amux".into(), "1dd2cd21-c4a7-46b9-9b97-51fccbe721a2".into()),
        ];
        let rs = conversations_are_not_shared(&pairs);
        let fails: Vec<&InvariantResult> = rs.iter().filter(|r| r.status != Status::Pass).collect();
        assert_eq!(
            fails.len(),
            2,
            "both shared conversations must fail: {rs:?}"
        );
        // BOTH lane names must appear in the observed value. "conversation
        // f035d084 is shared" without them sends the reader to the meta files to
        // work out who — which is the hand-search that found this originally.
        let obs: String = fails
            .iter()
            .map(|f| f.observed.clone())
            .collect::<Vec<_>>()
            .join(" ");
        for lane in [
            "mixpeek-general",
            "mixpeek-frustrations",
            "ts-gke",
            "ts-troubleshooting",
        ] {
            assert!(obs.contains(lane), "{lane} missing from the failure: {obs}");
        }
        // The healthy lane passes — a check that fails for everyone is not a check.
        assert_eq!(rs.iter().filter(|r| r.status == Status::Pass).count(), 1);
    }

    /// A lane with no conversation yet cannot collide, and must not be reported
    /// as sharing the empty string with every other new lane — which is what a
    /// naive group-by does, turning a fresh fleet into one giant failure.
    #[test]
    fn lanes_without_a_conversation_are_not_a_collision() {
        let pairs: Vec<(String, String)> = vec![
            ("a".into(), "".into()),
            ("b".into(), "".into()),
            ("c".into(), "   ".into()),
        ];
        assert!(conversations_are_not_shared(&pairs).is_empty());
    }

    fn mounted() -> Vec<(&'static str, &'static [&'static str])> {
        vec![
            ("/api/sessions/{name}/{*verb}", &["*"][..]),
            ("/api/board", &["GET", "POST"][..]),
            ("/api/workers", &["GET"][..]),
        ]
    }

    /// NEGATIVE CONTROL for the exact production incident: the CLI calls
    /// /api/workers/<n>/send, only the /api/sessions spelling is mounted.
    /// Pre-fix this is what production looked like, and the check must FAIL.
    #[test]
    fn detects_the_workers_send_405_that_shipped() {
        let callers = vec![CallerPath {
            method: "POST".into(),
            path: "/api/workers/amux/send".into(),
            source: "cli:amux".into(),
            interpolated: false,
            method_known: true,
        }];
        let rs = route_callers_have_routes(&mounted(), &callers);
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "the census MUST fail on the /api/workers/<n>/send gap — this is the \
             bug the spec names as the thing it should have caught"
        );
    }

    /// Gateway-owned paths are excluded, and ONLY those. A list that can never
    /// reach zero stops being read, but over-excluding hides real misses — so
    /// this pins both directions.
    #[test]
    fn only_gateway_owned_paths_are_excluded() {
        assert!(gateway_owned("/api/gateway/orgs"));
        assert!(gateway_owned("/api/stripe/checkout"));
        assert!(gateway_owned("/api/cloud-logout"));
        // Near-misses that this server DOES own must still be checked.
        assert!(
            !gateway_owned("/api/gatewayish"),
            "prefix must not swallow a sibling"
        );
        assert!(!gateway_owned("/api/board"));
        assert!(!gateway_owned("/api/sql"));
        assert!(
            !gateway_owned("/api/cloud-logout-extra"),
            "only the exact logout path"
        );
    }

    #[test]
    fn detects_a_lane_listed_as_its_own_reviewer() {
        let cards = vec![
            ("A-1".into(), "amux".into(), "amux".into()), // violation
            ("A-2".into(), "amux".into(), "AMUX".into()), // same, case-folded
            ("A-3".into(), "amux".into(), "creative-dna".into()), // fine
            ("A-4".into(), "amux".into(), "".into()),     // no reviewer: skipped
            ("A-5".into(), "".into(), "amux".into()),     // unowned: skipped
        ];
        let out = reviewer_is_independent(&cards);
        let failed: Vec<&str> = out
            .iter()
            .filter(|r| r.status != crate::invariants::Status::Pass)
            .map(|r| r.entity_key.as_str())
            .collect();
        assert_eq!(
            failed,
            vec!["A-1", "A-2"],
            "self-review, including case-folded"
        );
        assert_eq!(
            out.len(),
            3,
            "cards with no reviewer or no owner are not judged"
        );
    }

    /// ...and must PASS once the canonical spelling is mounted, or it is a
    /// check that always fires, which is the same as no check.
    #[test]
    fn passes_once_the_canonical_route_is_mounted() {
        let mut m = mounted();
        m.push(("/api/workers/{name}/{*verb}", &["*"][..]));
        let callers = vec![CallerPath {
            method: "POST".into(),
            path: "/api/workers/amux/send".into(),
            source: "cli:amux".into(),
            interpolated: false,
            method_known: true,
        }];
        let rs = route_callers_have_routes(&m, &callers);
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "must pass after the fix"
        );
    }

    /// A route that exists but lacks the VERB is the 405 case specifically, and
    /// must be reported differently from "missing" — the two have different
    /// fixes (mount vs add method).
    #[test]
    fn distinguishes_verb_missing_from_route_missing() {
        assert_eq!(
            match_route_full(&mounted(), "DELETE", "/api/board"),
            RouteMatch::MethodNotAllowed(vec!["GET".into(), "POST".into()])
        );
        assert_eq!(
            match_route_full(&mounted(), "GET", "/api/nope"),
            RouteMatch::Missing
        );
        assert_eq!(
            match_route_full(&mounted(), "POST", "/api/board"),
            RouteMatch::Ok
        );
    }

    /// THE FALSE-PASS GUARD. A substring/prefix matcher would call
    /// /api/workers/x/send "covered" by /api/workers and report health — the
    /// exact way this check could exist and still miss the incident.
    #[test]
    fn a_prefix_does_not_count_as_a_match() {
        assert_eq!(
            match_route_full(&mounted(), "POST", "/api/workers/amux/send"),
            RouteMatch::Missing,
            "/api/workers must NOT satisfy /api/workers/amux/send"
        );
    }

    /// A `{*rest}` wildcard must CONSUME at least one segment, which is axum's
    /// own rule and what `segments_match`'s comment already claims ("must have
    /// at least one segment left to consume").
    ///
    /// Found by `scripts/mutate.sh survey` on its first real run, not by
    /// reading: `return want.len() > i` flipped to `>=` and the entire
    /// negative_controls suite stayed green. So the arm that decides whether a
    /// wildcard route swallows its own prefix had a documented invariant, a
    /// comment explaining it, and nothing holding it. With `>=`,
    /// `/api/logs/{*rest}` would report `/api/logs` as mounted, which is the
    /// prefix-matching false pass the neighbouring cell exists to prevent,
    /// arriving through the one arm that cell does not reach.
    #[test]
    fn a_wildcard_tail_does_not_match_with_nothing_left_to_consume() {
        let pat = ["api", "logs", "{*rest}"];
        assert!(
            segments_match(&pat, &["api", "logs", "x"]),
            "a wildcard must match when there IS a segment to consume"
        );
        assert!(
            segments_match(&pat, &["api", "logs", "x", "y"]),
            "a wildcard must match a multi-segment tail"
        );
        assert!(
            !segments_match(&pat, &["api", "logs"]),
            "a wildcard tail must NOT match with zero segments left — that is the \
             prefix false-pass, one arm over"
        );
    }

    /// An extractor that found nothing must report Unknown, never a clean pass.
    /// The empty-grep trap: silence from a broken probe is indistinguishable
    /// from silence from a healthy system unless it is typed differently.
    #[test]
    fn no_callers_extracted_is_unknown_not_pass() {
        let rs = route_callers_have_routes(&mounted(), &[]);
        assert_eq!(rs.len(), 1);
        assert_eq!(
            rs[0].status,
            Status::Unknown,
            "empty extraction is a broken probe"
        );
    }

    /// NEGATIVE CONTROL: server.env key that never reached the process.
    #[test]
    fn detects_config_that_never_reached_the_process() {
        let envf = "AMUX_RS_SCHEDULER=true\nAMUX_OK=1\n";
        let rs = config_env_reaches_process(envf, &|k| match k {
            "AMUX_OK" => Some("1".into()),
            _ => None, // AMUX_RS_SCHEDULER never made it — the real incident
        });
        let failed: Vec<_> = rs.iter().filter(|r| r.status == Status::Fail).collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].entity_key, "AMUX_RS_SCHEDULER");
    }

    /// AMUX-3612. Drift alone was one output covering two states with OPPOSITE
    /// remedies: a value that will self-heal on the next redeploy, and one that
    /// never will because self-adoption re-execs with the inherited env. Both
    /// used to read as "different process value" and the invariant looked like
    /// chronic noise.
    ///
    /// Both arms asserted together on the same drift, because the claim is
    /// precisely that the two are TOLD APART — pinning one alone would pass
    /// against a version that prints the same sentence for both.
    #[test]
    fn drift_says_whether_a_restart_is_required_or_the_refresh_itself_broke() {
        let envf = "MARKED=want\nUNMARKED=want\n";
        let rs = config_env_reaches_process(envf, &|k| match k {
            "MARKED" | "UNMARKED" => Some("stale".into()),
            // Only MARKED is claimed as server-exported.
            crate::config::ENV_FROM_FILE_MARKER => Some("MARKED,SOMETHING_ELSE".into()),
            _ => None,
        });
        let get = |k: &str| {
            rs.iter()
                .find(|r| r.entity_key == k)
                .expect("a result per key")
        };

        let marked = get("MARKED");
        assert_eq!(marked.status, Status::Fail);
        assert_eq!(marked.evidence["class"], "config-drift-despite-refresh");
        assert!(
            marked
                .observed
                .contains("refreshed it on the last boot and did not"),
            "a marked key that drifted means the refresh path is broken: {}",
            marked.observed
        );

        let unmarked = get("UNMARKED");
        assert_eq!(unmarked.status, Status::Fail);
        assert_eq!(unmarked.evidence["class"], "config-drift-unmarked-lineage");
        assert!(
            unmarked.observed.contains("launchctl kickstart"),
            "an unmarked key must name the ONLY thing that clears it: {}",
            unmarked.observed
        );
        assert!(
            unmarked.observed.contains("Redeploying will not clear it"),
            "and must say the obvious remedy does not work, which is the part that cost the time: {}",
            unmarked.observed
        );
    }

    /// Quoted values must not be reported as drift — a value read with its
    /// quotes still attached is its own incident in this repo.
    #[test]
    fn quoted_values_are_not_false_drift() {
        let rs = config_env_reaches_process("K=\"v\"\n", &|_| Some("v".into()));
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "quotes must be stripped before comparing"
        );
    }

    /// AMUX-5006. The live shape that read as healthy: rows parked behind a
    /// DELIBERATE hold. `queue.has_live_consumer` passes all of them and is
    /// right to — the reaper never touches them — which is exactly why the
    /// fleet reported fine with 61 messages sitting up to 9.1 days.
    #[test]
    fn a_deliberate_hold_still_gets_a_deadline_on_the_claim_not_the_delivery() {
        let parked = |target: &str, age: f64| QueuedItem {
            queue: "steering".into(),
            target: target.into(),
            queued_at: 0.0 - age,
            target_idle: false,
            block_reason: Some("paused".into()),
            idle_since: None,
            target_selector_wait: false,
            queued_count: 1,
        };
        let day = 86_400.0;
        let bound = 72.0 * 3600.0;

        // The old check says healthy, and that verdict is not being changed.
        let nine_days = vec![parked("ts-gke", 9.1 * day)];
        let old = queue_has_live_consumer(&nine_days, 0.0, 300.0, 3_600.0);
        assert!(
            old.iter().all(|r| r.status == Status::Pass),
            "the reaper question is still answered 'no failure' for a deliberate hold"
        );

        // The new one does not.
        let rs = queue_parked_behind_hold(&nine_days, 0.0, bound);
        assert_eq!(rs.len(), 1, "one verdict per LANE, not one per row");
        assert_eq!(
            rs[0].status,
            Status::Fail,
            "9.1 days behind a hold is not healthy"
        );
        assert!(
            rs[0].observed.contains("ts-gke") && rs[0].observed.contains("paused"),
            "must name the lane and the hold: {}",
            rs[0].observed
        );

        // INSIDE the bound it passes, so the check is a deadline and not a
        // blanket complaint about holding.
        let fresh = vec![parked("ts-gke", 3600.0)];
        assert!(
            queue_parked_behind_hold(&fresh, 0.0, bound)
                .iter()
                .all(|r| r.status == Status::Pass),
            "an hour behind a paused lane is ordinary"
        );

        // THE COUNT COMES FROM THE LANE, NOT FROM THE ITEM LIST, and this is the
        // assertion that was wrong first. The monitor groups the queue
        // (`GROUP BY session`), so it builds ONE item per lane however deep the
        // queue is — the shipped invariant said "1 message(s) parked for
        // 'ts-gke'" while steering_queue held 21. The original test constructed
        // 21 items itself, which the real caller never does, so it passed while
        // production printed 1.
        let deep = vec![QueuedItem {
            queued_count: 21,
            ..parked("ts-gke", 9.1 * day)
        }];
        let rs = queue_parked_behind_hold(&deep, 0.0, bound);
        assert_eq!(rs.len(), 1, "one lane must produce one finding");
        assert!(
            rs[0].observed.contains("21 message(s)"),
            "the LANE's queue depth belongs in the verdict, not the number of items the \
             caller happened to build: {}",
            rs[0].observed
        );

        // A REAPABLE reason is the other check's business, not this one's.
        let reapable = vec![QueuedItem {
            queue: "steering".into(),
            target: "ghost".into(),
            queued_at: 0.0 - 9.1 * day,
            target_idle: false,
            block_reason: Some("archived".into()),
            idle_since: None,
            target_selector_wait: false,
            queued_count: 1,
        }];
        assert!(
            queue_parked_behind_hold(&reapable, 0.0, bound).is_empty(),
            "archived rows belong to the reaper and to queue.has_live_consumer"
        );
    }

    /// A REPORT THAT NAMES NO ACTION IS A REPORT NOBODY CAN CLOSE.
    ///
    /// `queue_parked_behind_hold` is permanently red by design: 61 of this
    /// fleet's 168 lanes are paused on purpose, nothing drains a queue on
    /// resume, and AMUX-5006 argued correctly that the fleet must stop calling
    /// that healthy. What the verdict was missing is the other half of ethos
    /// rule 3 — the state is not the LANE's to fix, so the line has to say
    /// whose it is and what they would run. Both remedies are named because
    /// they do different things: resuming delivers the messages, draining
    /// discards them.
    ///
    /// The route half is the part that can rot without anyone noticing, which
    /// is why it is asserted against the inventory instead of eyeballed.
    #[test]
    fn a_parked_queue_verdict_names_a_remedy_that_still_exists() {
        let bound = 72.0 * 3600.0;
        let deep = vec![QueuedItem {
            queue: "steering".into(),
            target: "ts-gke".into(),
            queued_at: 0.0 - 9.1 * 86_400.0,
            target_idle: false,
            block_reason: Some("paused".into()),
            idle_since: None,
            target_selector_wait: false,
            queued_count: 21,
        }];
        let rs = queue_parked_behind_hold(&deep, 0.0, bound);
        assert_eq!(rs.len(), 1);
        let observed = &rs[0].observed;

        // The CONCRETE path, with the lane substituted. A reader must be able
        // to paste it, not derive it.
        assert!(
            observed.contains("/api/workers/ts-gke/steer"),
            "the verdict must name the drain route for THIS lane: {observed}"
        );
        assert!(
            !observed.contains("{id}"),
            "the placeholder leaked into the reader's copy: {observed}"
        );
        // Resuming is the other remedy and it is the one that DELIVERS, so it
        // has to be there too or the verdict reads as "discard or live with it".
        assert!(
            observed.contains("resume"),
            "resuming is the remedy that delivers rather than discards: {observed}"
        );
        // THE FLAG IS THE WHOLE REMEDY FOR THIS POPULATION. Measured on the
        // live DB 2026-09-23: all 61 rows parked behind a hold carry a system
        // guard (54 task-callback, 6 board-drive, 1 staged-guard, 1
        // deferred-automation), and the clear-all path spares system rows by
        // design. A verdict naming the bare DELETE sends the reader to a call
        // that answers cleared:0 and looks broken.
        assert!(
            observed.contains("include_system"),
            "without the flag the drain removes nothing from a parked queue: {observed}"
        );

        // THE ROUTE MUST STILL BE MOUNTED. Remove the entry from ROUTE_TABLE
        // and this reddens, so the sentence cannot outlive the route.
        let entry = crate::api::request_log::ROUTE_TABLE
            .iter()
            .find(|e| e.path == PARKED_QUEUE_REMEDY_ROUTE)
            .unwrap_or_else(|| {
                panic!("{PARKED_QUEUE_REMEDY_ROUTE} is not in ROUTE_TABLE, so the verdict is \
                        telling every reader to call a route the inventory does not declare")
            });
        assert!(
            entry.methods.contains(&"*") || entry.methods.contains(&"DELETE"),
            "the verdict says DELETE, the inventory allows {:?}",
            entry.methods
        );
    }

    /// NEGATIVE CONTROL: the producer-without-consumer shape. An old item in
    /// front of an IDLE target is proof the consumer is not running.
    #[test]
    fn detects_a_queue_whose_consumer_is_dead() {
        let items = vec![QueuedItem {
            queue: "steering".into(),
            target: "amux-rust".into(),
            queued_at: 0.0,
            target_idle: true,
            block_reason: None,
            idle_since: None,
            target_selector_wait: false,
            queued_count: 1,
        }];
        let rs = queue_has_live_consumer(&items, 7_560.0, 300.0, 3_600.0); // 2h6m, the real age
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "must detect the dead consumer"
        );
    }

    /// AMUX-3473, the flap that refiled across 18 entities: the check must
    /// share the predicates of the mechanisms it describes. An unroutable row
    /// INSIDE the dead-letter deadline has a scheduled fate (pass); PAST the
    /// deadline the reaper failed and it fails as dead-letter-wedged; and a
    /// `not-running` row is KEPT by design (the 08-19 panic: an outage and a
    /// dead lane are indistinguishable by age, and every row delivered on
    /// restart) so it passes however old.
    #[test]
    fn the_check_shares_the_reaper_and_outage_predicates() {
        let mk = |reason: &str, queued_at: f64| QueuedItem {
            queue: "steering".into(),
            target: "OWNER".into(),
            queued_at,
            target_idle: false,
            block_reason: Some(reason.into()),
            idle_since: None,
            target_selector_wait: false,
            queued_count: 1,
        };
        // Inside the reaper's deadline: sanctioned wait, pass.
        let rs = queue_has_live_consumer(&[mk("no-env-file", 6_000.0)], 7_560.0, 300.0, 3_600.0);
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "a row the reaper will reap is scheduled fate, not a failure: {rs:?}"
        );
        // Past the deadline: the reaper is wedged — the louder fact.
        let rs = queue_has_live_consumer(&[mk("no-env-file", 0.0)], 7_560.0, 300.0, 3_600.0);
        let f = rs
            .iter()
            .find(|r| r.status == Status::Fail)
            .expect("past-deadline must fail");
        assert_eq!(
            f.evidence["class"].as_str(),
            Some("dead-letter-wedged"),
            "{}",
            f.evidence
        );
        assert!(
            f.observed.contains("PAST the dead-letter deadline"),
            "{}",
            f.observed
        );
        // not-running: kept by design, passes at any age.
        let rs = queue_has_live_consumer(&[mk("not-running", 0.0)], 7_560.0, 300.0, 3_600.0);
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "a stopped-but-registered lane keeps its queue deliberately: {rs:?}"
        );

        // AMUX-3814: rate-limited is the reason AMUX-3473's fix did not
        // enumerate, so this check claimed "the reaper did not reap it" about
        // rows the reaper deliberately never reaps — 56 failing evaluations
        // over 8 days on a lane doing exactly the right thing, waiting out a
        // limit that lifts by itself.
        //
        // THE PREDICATE IS NOW SHARED, so the loop below is over the reaper's
        // own answer rather than a list copied here. A new non-reapable reason
        // added to `reason_is_reapable` cannot re-break this the way
        // `rate-limited` did.
        for reason in ["rate-limited", "not-running"] {
            assert!(
                !crate::api::session_verbs::reason_is_reapable(reason),
                "{reason} must not be reapable, or this cell proves nothing"
            );
            let rs = queue_has_live_consumer(&[mk(reason, 0.0)], 7_560.0, 300.0, 3_600.0);
            assert!(
                rs.iter().all(|r| r.status == Status::Pass),
                "{reason} waits by design at any age, so there is no deadline to be past: {rs:?}"
            );
        }
        // THE CONTROL, restated against the shared predicate: the reasons the
        // reaper DOES act on must still fail past the deadline. A version that
        // passed everything would satisfy every assertion above and delete the
        // wedge detection this invariant exists for.
        for reason in ["no-env-file", "archived"] {
            assert!(
                crate::api::session_verbs::reason_is_reapable(reason),
                "{reason} is reapable"
            );
            let rs = queue_has_live_consumer(&[mk(reason, 0.0)], 7_560.0, 300.0, 3_600.0);
            assert!(
                rs.iter().any(|r| r.status == Status::Fail),
                "{reason} past the deadline is a wedged reaper and must still fail: {rs:?}"
            );
        }
    }

    /// AMUX-3084 / AMUX-3111: a target that is not a live consumer at all (its
    /// env file is gone after the amux-rust->amux rename) must read as
    /// UNROUTABLE, not as an idle consumer with lagging delivery. Before this the
    /// invariant branched only on target_idle and reported the ghost as
    /// producer-without-consumer, sending the reader to "wait for the consumer"
    /// when the truth was "this consumer will never exist".
    #[test]
    fn a_ghost_target_reads_as_unroutable_not_a_dead_consumer() {
        let items = vec![QueuedItem {
            queue: "steering".into(),
            target: "amux-rust".into(),
            queued_at: 0.0,
            target_idle: true, // carries a stale, never-decaying idle report (AMUX-2646)
            block_reason: Some("no-env-file".into()),
            idle_since: None,
            target_selector_wait: false,
            queued_count: 1,
        }];
        // Post-AMUX-3473: the ghost still fails, but only PAST the reaper's
        // deadline (2h6m old vs a 1h deadline here), and the class names the
        // wedged reaper — the discriminator one level deeper than AMUX-3084's.
        let rs = queue_has_live_consumer(&items, 7_560.0, 300.0, 3_600.0);
        let f = rs
            .iter()
            .find(|r| r.status == Status::Fail)
            .expect("a row past the dead-letter deadline must still fail");
        assert_eq!(
            f.evidence["class"].as_str(),
            Some("dead-letter-wedged"),
            "a ghost target must be classed unroutable, not producer-without-consumer: {}",
            f.evidence
        );
        assert!(
            f.observed.contains("UNROUTABLE"),
            "the observed sentence must name the routability fault: {}",
            f.observed
        );
    }

    /// NEGATIVE CONTROL, rebuilt from the incident's own artifact: the exact
    /// row `amux-rust` had on 2026-08-09 — a card reading `idle` behind a
    /// 1076-second-old `stop-hook-test` report, over a pane that was mid-turn.
    #[test]
    fn detects_the_card_that_said_idle_while_the_pane_was_working() {
        let lanes = vec![LaneTruth {
            name: "amux-rust".into(),
            status: "idle".into(),
            status_explain: json!({"decided_by": "report"}),
            pane_says_working: true,
            report_state: "idle".into(),
            report_age_s: 1076.0,
            report_source: "stop-hook-test".into(),
            report_origin: String::new(),
        }];
        let rs = status_agrees_with_pane(&lanes);
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "must detect a card that contradicts its own pane"
        );
        assert_eq!(
            rs[0].entity_key, "amux-rust",
            "the failure must name the lane"
        );
    }

    /// AMUX-3474, the flap that filed ~100 per-entity cards: a FRESH idle
    /// report under a working pane is the turn-boundary race (Stop landed,
    /// the next steered prompt began, its report in flight) and must PASS;
    /// the same disagreement AGED past the grace is the dropped-report /
    /// fabricated-report case and must still fail (the 1076s incident cell
    /// above stays red).
    #[test]
    fn a_fresh_idle_report_under_a_working_pane_is_a_race_not_a_contradiction() {
        let lanes = vec![LaneTruth {
            name: "amux-gtm".into(),
            status: "idle".into(),
            status_explain: json!({"decided_by": "report"}),
            pane_says_working: true,
            report_state: "idle".into(),
            report_age_s: 8.0,
            report_source: "stop-hook".into(),
            report_origin: "amux-gtm".into(),
        }];
        assert!(
            status_agrees_with_pane(&lanes)
                .iter()
                .all(|r| r.status == Status::Pass),
            "a seconds-old idle report over a working pane is the routine race — \
             failing it is the flap that buried the board"
        );
    }

    #[test]
    fn codex_pane_disagreement_records_the_deciding_signal_and_uses_its_age() {
        let mut lane = LaneTruth {
            name: "mvs-research".into(),
            status: "idle".into(),
            pane_says_working: true,
            report_state: "idle".into(),
            report_age_s: 107736.0,
            report_source: "stop-hook".into(),
            report_origin: "mvs-research".into(),
            status_explain: json!({"decided_by": "codex_rollout",
                "report": {"applied": false, "from_this_life": false},
                "codex_rollout": {"state": "idle", "age_s": 8.0,
                    "boundary": "task_complete", "applied": true,
                    "rollout_file": "rollout-sibling.jsonl"}}),
        };
        assert_eq!(
            status_agrees_with_pane(&[lane.clone()])[0].status,
            Status::Pass,
            "a fresh provider boundary has grace even when an ignored hook is days old"
        );
        lane.status_explain["codex_rollout"]["age_s"] = json!(3000.0);
        // Conversely, a fresh ignored hook cannot hide an aged contradiction.
        lane.report_age_s = 1.0;
        let r = status_agrees_with_pane(&[lane.clone()]).remove(0);
        assert_eq!(r.status, Status::Fail);
        assert!(r.observed.contains("decided_by=codex_rollout"), "{r:?}");
        assert_eq!(r.evidence["status_explain"], lane.status_explain);
        assert_eq!(r.evidence["idle_signal_age_s"], json!(3000.0));
        assert_eq!(
            r.evidence["class"],
            "derived-idle-disagrees-with-working-pane"
        );
    }

    /// ...and must NOT fire in the other direction. A lane reported `active`
    /// with a quiet pane is a long tool call or a subagent, which is normal —
    /// a check that fires on normal operation is one people switch off.
    #[test]
    fn does_not_fire_on_an_active_card_over_a_quiet_pane() {
        let lanes = vec![LaneTruth {
            name: "amux".into(),
            status: "active".into(),
            status_explain: json!({"decided_by": "report"}),
            pane_says_working: false,
            report_state: "active".into(),
            report_age_s: 4.0,
            report_source: "tool-hook".into(),
            report_origin: "amux".into(),
        }];
        assert!(status_agrees_with_pane(&lanes)
            .iter()
            .all(|r| r.status == Status::Pass));
    }

    /// The agreeing case must PASS rather than being unrepresentable — a check
    /// whose only outcome is failure cannot tell health from silence.
    #[test]
    fn passes_when_the_card_and_the_pane_agree() {
        let lanes = vec![LaneTruth {
            name: "amux".into(),
            status: "active".into(),
            status_explain: json!({"decided_by": "report"}),
            pane_says_working: true,
            report_state: "active".into(),
            report_age_s: 2.0,
            report_source: "tool-hook".into(),
            report_origin: "amux".into(),
        }];
        assert!(status_agrees_with_pane(&lanes)
            .iter()
            .all(|r| r.status == Status::Pass));
    }

    /// AMUX-3047, rebuilt from the incident artifact: gtm-engine derived
    /// `active` while its stop-hook had posted `idle` 30s earlier (inside the
    /// 60s window) and the pane was a quiet "✻ Crunched for 1m 7s" prompt. The
    /// log-signal must catch this class — a fresh self-report overridden.
    #[test]
    fn fresh_idle_report_contradiction_fires_on_active_over_fresh_idle() {
        let lanes = vec![LaneTruth {
            name: "gtm-engine".into(),
            status: "active".into(),
            status_explain: json!({"decided_by": "report"}),
            pane_says_working: false,
            report_state: "idle".into(),
            report_age_s: 30.0,
            report_source: "stop-hook".into(),
            report_origin: "gtm-engine".into(),
        }];
        let rs = status_contradicts_fresh_idle_report(&lanes);
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "must flag active derived over a fresh idle self-report + quiet pane"
        );
        assert_eq!(
            rs[0].entity_key, "gtm-engine",
            "the failure must name the lane"
        );
    }

    /// Must NOT fire once the idle report ages past the window: a still-writing
    /// subagent flipping it active then is the bounded late correction, not a
    /// bug. A check that fires on legitimate behaviour gets switched off.
    #[test]
    fn fresh_idle_report_contradiction_silent_on_a_stale_report() {
        let lanes = vec![LaneTruth {
            name: "gtm-engine".into(),
            status: "active".into(),
            status_explain: json!({"decided_by": "report"}),
            pane_says_working: false,
            report_state: "idle".into(),
            report_age_s: 120.0, // past the 60s window
            report_source: "stop-hook".into(),
            report_origin: "gtm-engine".into(),
        }];
        assert!(status_contradicts_fresh_idle_report(&lanes)
            .iter()
            .all(|r| r.status == Status::Pass));
    }

    /// Must NOT fire when the pane genuinely IS generating — then `active` is
    /// correct regardless of any report, and this is not an override.
    #[test]
    fn fresh_idle_report_contradiction_silent_when_pane_is_working() {
        let lanes = vec![LaneTruth {
            name: "gtm-engine".into(),
            status: "active".into(),
            status_explain: json!({"decided_by": "report"}),
            pane_says_working: true,
            report_state: "idle".into(),
            report_age_s: 30.0,
            report_source: "stop-hook".into(),
            report_origin: "gtm-engine".into(),
        }];
        assert!(status_contradicts_fresh_idle_report(&lanes)
            .iter()
            .all(|r| r.status == Status::Pass));
    }

    /// ...and must NOT fire for a deep queue behind a BUSY worker, which is
    /// correct behaviour. A check that flags normal operation gets ignored, and
    /// then it is not a check.
    #[test]
    fn does_not_fire_for_a_queue_behind_a_busy_worker() {
        let items = vec![QueuedItem {
            queue: "steering".into(),
            target: "amux-rust".into(),
            queued_at: 0.0,
            target_idle: false, // mid-turn: queueing is the POINT
            block_reason: None,
            idle_since: None,
            target_selector_wait: false, // pane genuinely shows a live turn, not a selector
            queued_count: 1,
        }];
        let rs = queue_has_live_consumer(&items, 7_560.0, 300.0, 3_600.0);
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "a deep queue behind a busy worker is correct, not a fault"
        );
    }

    /// AF-219: the same "reports active, not idle, no block_reason" shape as the
    /// control above, but the pane scrape shows the lane parked at a selector
    /// instead of genuinely mid-turn. The report cannot tell these apart (an
    /// `active` report has no staleness bound, since the only exit is the turn
    /// ending, and a turn blocked on a human never ends) -- this is the missing
    /// branch, verified against both directions so the mutation is real:
    /// flipping `target_selector_wait` to false must fall through to the PASS
    /// above, not fail regardless of the field.
    #[test]
    fn a_lane_parked_on_a_human_decision_is_not_a_busy_worker() {
        let items = vec![QueuedItem {
            queue: "steering".into(),
            target: "amux".into(),
            queued_at: 0.0,
            target_idle: false, // report still says "active": the Stop hook never fired
            block_reason: None,
            idle_since: None,
            target_selector_wait: true, // but the pane shows a live AskUserQuestion selector
            queued_count: 1,
        }];
        // Inside the delivery loop's own tick window: not yet worth surfacing.
        let rs = queue_has_live_consumer(&items, 120.0, 300.0, 3_600.0);
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "a selector wait under the stale threshold is not yet a finding: {rs:?}"
        );
        // Past it -- the 08-25 incident's own shape (5.5h old, still parked).
        let rs = queue_has_live_consumer(&items, 7_560.0, 300.0, 3_600.0);
        let f = rs
            .iter()
            .find(|r| r.status == Status::Fail)
            .expect("a lane parked on a human past the deadline must surface, not read as busy");
        assert_eq!(
            f.evidence["class"].as_str(),
            Some("waiting-on-human"),
            "{}",
            f.evidence
        );
    }

    /// An INDENTED block in a doc comment is a Markdown code block, so rustdoc
    /// compiles it as Rust and `cargo test --doc` fails on it (AMUX-3577).
    ///
    /// This turned main red for three consecutive commits. It slipped through
    /// every local gate because the routine everyone here runs is
    /// `cargo test -p amux-server --lib`, and `--lib` DOES NOT RUN DOCTESTS —
    /// so the tree was green locally and red in CI, which reads as a CI problem
    /// rather than a source one. Putting the check in the lib suite is the
    /// point: it has to fail where people actually look.
    ///
    /// The rule is precise, and the precision is what keeps it from crying
    /// wolf. An indented block is only a code block when a BLANK doc line
    /// precedes it; otherwise it is a lazy paragraph continuation and is
    /// harmless. This file contains one of each, which is why only one failed.
    #[test]
    fn no_doc_comment_indents_a_block_into_an_accidental_doctest() {
        for (path, src) in [
            ("invariants/checks.rs", include_str!("checks.rs")),
            ("invariants/monitor.rs", include_str!("monitor.rs")),
        ] {
            let lines: Vec<&str> = src.lines().collect();
            let mut fenced = false;
            for (i, line) in lines.iter().enumerate() {
                let t = line.trim_start();
                if t.starts_with("/// ```") || t.starts_with("//! ```") {
                    fenced = !fenced;
                    continue;
                }
                if fenced {
                    continue;
                }
                let Some(body) = t.strip_prefix("///").or_else(|| t.strip_prefix("//!")) else {
                    continue;
                };
                // Four spaces of body after the marker is the code-block trigger.
                if !body.starts_with("    ") || body.trim().is_empty() {
                    continue;
                }
                let prev = i
                    .checked_sub(1)
                    .map(|j| lines[j].trim_start())
                    .unwrap_or("");
                let prev_is_blank_doc = prev == "///" || prev == "//!";
                assert!(
                    !prev_is_blank_doc,
                    "{path}:{} indents a block after a blank doc line — rustdoc will compile it \
                     as Rust and `cargo test --doc` will fail. Fence it as ```text instead.\n  {line}",
                    i + 1
                );
            }
        }
    }

    /// AMUX-3572, rebuilt from the incident's own artifact rather than from the
    /// case that is easy to construct. The recorded observed string was
    /// "undelivered for 308s while target is IDLE" against a 300s threshold, on
    /// a lane whose turns routinely run past 300s. So the age had already
    /// cleared the threshold while the lane was legitimately BUSY, and the
    /// check fired on the instant of the busy->idle transition, then cleared
    /// once delivery ran seconds later: 629 occurrences and an auto-filed card
    /// for an incident that had already healed.
    ///
    /// The pair is the point. Both rows are idle with an identically-aged item;
    /// only the time spent idle differs. A check that reads `queued_at` cannot
    /// separate them and fails both.
    #[test]
    fn idle_is_measured_from_when_the_lane_went_idle_not_from_queued_at() {
        let now = 1_000_000.0;
        let mk = |idle_since: f64| QueuedItem {
            queue: "steering".into(),
            target: "amux".into(),
            queued_at: now - 308.0, // the incident's own age
            target_idle: true,
            block_reason: None,
            idle_since: Some(idle_since),
            target_selector_wait: false,
            queued_count: 1,
        };

        // Just went idle after a long turn: the queue has had 5s to drain.
        let rs = queue_has_live_consumer(&[mk(now - 5.0)], now, 300.0, 3_600.0);
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "a lane 5s into being idle has not failed to drain; this is the false \
             positive that filed AMUX-3572"
        );

        // CONTROL: same item age, but idle the whole time. Still a real wedge.
        let rs = queue_has_live_consumer(&[mk(now - 308.0)], now, 300.0, 3_600.0);
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "a lane idle for the item's whole life IS the producer-without-consumer \
             incident and must still fail"
        );

        // A report with no timestamp must not become an excuse: fall back to the
        // queued clock so a stuck consumer is never silently passed.
        let no_ts = QueuedItem {
            idle_since: None,
            ..mk(0.0)
        };
        let rs = queue_has_live_consumer(&[no_ts], now, 300.0, 3_600.0);
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "missing idle_since must degrade to the old behaviour, not to a pass"
        );
    }

    // -- session.self_reports_landing (the 2026-08-13 reporting outage) --------

    /// THE INCIDENT'S OWN ARTIFACT: the 2026-08-13 fleet, freshest report from
    /// `wingtip` at 7379s and everything else 40h+. The check must FAIL and name
    /// the freshest lane and its age — the fleet MINIMUM is what discriminates a
    /// dead control plane from a legitimately quiet lane.
    #[test]
    fn a_fleet_whose_youngest_report_is_hours_old_fails() {
        // Ages drawn from the real outage: one 2h outlier, the rest ~40h.
        let mut lanes: Vec<LaneReport> = (0..47)
            .map(|i| LaneReport {
                name: format!("lane-{i}"),
                report_age_s: Some(143_000.0 + i as f64),
                // Idle: their last report was a stop-hook and ages by design.
                last_state: "idle".into(),
            })
            .collect();
        lanes.push(LaneReport {
            name: "wingtip".into(),
            report_age_s: Some(7_379.0),
            last_state: "active".into(),
        });
        let rs = self_reports_landing(&lanes, 10, 3600.0);
        assert_eq!(rs.len(), 1);
        assert_eq!(
            rs[0].status,
            Status::Fail,
            "youngest 7379s > 3600s must fail: {rs:?}"
        );
        // Names the freshest lane and age, so the reader does not re-derive it.
        assert!(
            rs[0].observed.contains("wingtip"),
            "must name freshest lane: {}",
            rs[0].observed
        );
        assert!(
            rs[0].observed.contains("7379"),
            "must state the age: {}",
            rs[0].observed
        );
    }

    /// A healthy fleet: someone reported seconds ago, so the minimum is fresh
    /// even though most lanes are idle-and-quiet. Must PASS — a check that fires
    /// on the normal steady state gets ignored, and then it is not a check.
    #[test]
    fn a_fleet_with_one_fresh_report_passes_even_if_most_are_stale() {
        let mut lanes: Vec<LaneReport> = (0..40)
            .map(|i| LaneReport {
                name: format!("idle-{i}"),
                report_age_s: Some(30_000.0),
                last_state: "idle".into(),
            })
            .collect();
        lanes.push(LaneReport {
            name: "busy".into(),
            report_age_s: Some(4.0),
            last_state: "active".into(),
        });
        let rs = self_reports_landing(&lanes, 10, 3600.0);
        assert!(
            rs.iter().all(|r| r.status == Status::Pass),
            "a fresh fleet minimum is healthy even behind idle lanes: {rs:?}"
        );
    }

    /// Not one lane has ever reported: the control plane is fully down — a
    /// distinct, louder failure than a merely-stale minimum.
    #[test]
    fn a_fleet_with_zero_reports_fails_as_control_plane_down() {
        let lanes: Vec<LaneReport> = (0..20)
            .map(|i| LaneReport {
                name: format!("l-{i}"),
                report_age_s: None,
                last_state: String::new(),
            })
            .collect();
        let rs = self_reports_landing(&lanes, 10, 3600.0);
        assert_eq!(rs[0].status, Status::Fail);
        assert!(rs[0].observed.contains("0 of 20"), "{}", rs[0].observed);
    }

    /// AMUX-4917. A FLEET THAT IS MERELY QUIET IS NOT A DEAD CONTROL PLANE.
    ///
    /// Every lane is idle and every report is stale, which is exactly what a
    /// healthy fleet looks like overnight: an idle lane's last report is its
    /// stop-hook and then ages forever by design. Reading that as an outage is
    /// what filed this check 166 times, including a 2026-09-20 occurrence that
    /// was 79 seconds over its own threshold.
    ///
    /// Unknown, not Pass: nothing here proves the hooks work either, and the
    /// message must name the condition that is missing.
    #[test]
    fn an_all_idle_fleet_is_unknown_not_an_outage() {
        let lanes: Vec<LaneReport> = (0..40)
            .map(|i| LaneReport {
                name: format!("idle-{i}"),
                report_age_s: Some(30_000.0),
                last_state: "idle".into(),
            })
            .collect();
        let rs = self_reports_landing(&lanes, 10, 3600.0);
        assert_eq!(rs.len(), 1);
        assert_eq!(
            rs[0].status,
            Status::Unknown,
            "an all-idle fleet is quiet, not a reported outage: {rs:?}"
        );
        assert!(
            rs[0].observed.contains("active"),
            "must name the missing condition, that no lane is mid-turn: {}",
            rs[0].observed
        );
    }

    /// AMUX-4917, the other direction, and the one that matters most: narrowing
    /// this check must not buy silence. A lane whose last report says `active`
    /// emits on every tool use, so a stale one is a hook that died MID-TURN.
    /// That still fails, and it fails even though a sibling lane is reporting
    /// fresh, because the fleet minimum would otherwise hide it.
    #[test]
    fn a_lane_stale_while_reporting_active_still_fails() {
        let mut lanes: Vec<LaneReport> = (0..40)
            .map(|i| LaneReport {
                name: format!("idle-{i}"),
                report_age_s: Some(30_000.0),
                last_state: "idle".into(),
            })
            .collect();
        // A healthy neighbour, so the fleet minimum is fresh.
        lanes.push(LaneReport {
            name: "healthy".into(),
            report_age_s: Some(5.0),
            last_state: "idle".into(),
        });
        // The dead hook: says it is working, has not reported in two hours.
        lanes.push(LaneReport {
            name: "wedged".into(),
            report_age_s: Some(7_200.0),
            last_state: "active".into(),
        });
        let rs = self_reports_landing(&lanes, 10, 3600.0);
        assert_eq!(rs.len(), 1);
        assert_eq!(
            rs[0].status,
            Status::Fail,
            "a lane claiming `active` with a two-hour-old report is a hook that died mid-turn: {rs:?}"
        );
        assert!(
            rs[0].observed.contains("wedged"),
            "must name the lane whose hook stopped: {}",
            rs[0].observed
        );
    }

    /// A one- or two-lane box must read Unknown, never fire: a genuine quiet
    /// spell is plausible there, and a false alarm trains the reader to skim.
    #[test]
    fn a_tiny_fleet_is_unknown_not_a_false_alarm() {
        let lanes = vec![LaneReport {
            name: "solo".into(),
            report_age_s: Some(999_999.0),
            last_state: "active".into(),
        }];
        let rs = self_reports_landing(&lanes, 10, 3600.0);
        assert_eq!(
            rs[0].status,
            Status::Unknown,
            "too-small fleet must be Unknown: {rs:?}"
        );
    }

    /// AMUX-3468 both directions: a guarded-absent family (tunnel, AF-63
    /// preflight) PASSES while unrouted — a permanent red on a documented
    /// absence trains skimming — and the exclusion SELF-EXPIRES: mounting the
    /// family turns the entry itself into the failure. A sibling near-miss
    /// stays guarded (the over-exclusion hazard the GATEWAY_OWNED comment
    /// warns about).
    #[test]
    fn a_caller_guarded_absent_family_passes_until_it_is_mounted() {
        let mounted: Vec<(&str, &[&str])> = vec![("/api/board", &["GET"])];
        let callers = vec![
            CallerPath {
                method: "POST".into(),
                path: "/api/tunnel/start".into(),
                source: "amux-cli".into(),
                interpolated: false,
                method_known: true,
            },
            CallerPath {
                method: "GET".into(),
                path: "/api/tunnel2/x".into(),
                source: "amux-cli".into(),
                interpolated: false,
                method_known: true,
            },
        ];
        // Its OWN exempt list, not the live one: this pins the MECHANISM, and
        // the live list legitimately empties as families get mounted.
        let guarded: &[&str] = &["/api/tunnel/"];
        let rs = route_callers_have_routes_with(&mounted, &callers, guarded);
        let by_ent = |e: &str| rs.iter().find(|r| r.entity_key == e).unwrap();
        assert_eq!(
            by_ent("POST /api/tunnel/start").status,
            Status::Pass,
            "documented absence with a preflighting caller must not be a permanent red"
        );
        assert_eq!(
            by_ent("GET /api/tunnel2/x").status,
            Status::Fail,
            "a sibling outside the prefix stays guarded"
        );
        // Mount the family: the exclusion is now stale and must SAY SO.
        let mounted2: Vec<(&str, &[&str])> =
            vec![("/api/board", &["GET"]), ("/api/tunnel/start", &["POST"])];
        let rs2 = route_callers_have_routes_with(&mounted2, &callers, guarded);
        let row = rs2
            .iter()
            .find(|r| r.entity_key == "POST /api/tunnel/start")
            .unwrap();
        assert_eq!(row.status, Status::Fail);
        assert!(row.observed.contains("STALE"), "{}", row.observed);
    }

    /// AF-453, both arms. A check that flags every mounted route would satisfy
    /// the first assertion alone and be worthless, so the healthy-route arm is
    /// what makes this a test rather than a tautology.
    /// AF-298 follow-up. "0% 2xx" cannot tell a DEAD route from a working
    /// authorization gate, and this check reported one of each with the same
    /// sentence. Live specimen, 2026-09-07: `POST /api/email/reply 0/12 2xx` was
    /// filed as not answering while all 12 were 403s from the external-email
    /// gate refusing exactly as designed (`external_email_allowed` is false for
    /// all 132 sessions, deliberately, because external mail is drafted for the
    /// owner to send).
    ///
    /// The verdict does not change: a mounted route with no 2xx is still worth a
    /// human look, and suppressing 4xx-only shapes would hide `GET
    /// /api/workers/{id}`, whose 404s are wrong. What changes is that the split
    /// is PUBLISHED beside the count, so a reader can tell the two apart without
    /// going to the request log. Ethos rule 4: name what should appear beside
    /// the answer.
    #[test]
    fn a_refusing_gate_and_a_dead_route_are_told_apart_in_the_evidence() {
        let mounted: Vec<(&str, &[&str])> =
            vec![("/api/land", &["POST"]), ("/api/sql/run", &["GET"])];
        let rows = vec![
            // A GATE doing its job: answered every time, refused every time.
            RouteOutcomeRow {
                method: "POST".into(),
                shape: "/api/land".into(),
                n: 12,
                ok: 0,
                client_err: 12,
                server_err: 0,
                unavailable: 0,
                ..Default::default()
            },
            // A route actually FAILING. Same 0% 2xx, opposite meaning.
            //
            // THIS ROW USED TO BE THE REAL `GET /api/torrents 0/44 (0 4xx, 44
            // 5xx)`, cast as the dead route. It was never one: all 44 were 503s
            // from `aria2_down()` naming the daemon and the command to start it
            // (AMUX-4545). The fixture encoded the misreading it was written to
            // illustrate, so the check kept filing that route and the suite kept
            // agreeing with it. A non-503 5xx is the honest example.
            RouteOutcomeRow {
                method: "GET".into(),
                shape: "/api/sql/run".into(),
                n: 44,
                ok: 0,
                client_err: 0,
                server_err: 44,
                unavailable: 0,
                ..Default::default()
            },
        ];
        let rs = mounted_routes_answer(&rows, &mounted);
        let fails: Vec<_> = rs.iter().filter(|r| r.status == Status::Fail).collect();
        assert_eq!(fails.len(), 2, "both are still reported: {rs:?}");

        let gate = fails
            .iter()
            .find(|r| r.entity_key == "POST /api/land")
            .expect("the gate is reported");
        let dead = fails
            .iter()
            .find(|r| r.entity_key == "GET /api/sql/run")
            .expect("the dead route is reported");

        // THE DISCRIMINATOR. Without the split both observed lines read "0/N 2xx"
        // and nothing in the payload separates a refusal from a failure.
        assert!(
            gate.observed.contains("(0 2xx, 0 3xx, 12 4xx, 0 5xx)"),
            "the gate must publish its refusal shape: {}",
            gate.observed
        );
        assert!(
            dead.observed.contains("(0 2xx, 0 3xx, 0 4xx, 44 5xx)"),
            "the dead route must publish its failure shape: {}",
            dead.observed
        );
        assert_eq!(
            gate.evidence["detail"]["refusal_shaped"],
            serde_json::json!(true)
        );
        assert_eq!(
            dead.evidence["detail"]["refusal_shaped"],
            serde_json::json!(false)
        );
    }

    /// A DECLARED REFUSAL ROUTE'S 4xx ARE ANSWERS, ITS 5xx ARE NOT (AF-1072).
    /// Three cells: the live specimen passes, the same route failing with 5xx
    /// still fails, and an undeclared route with the same split still fails.
    #[test]
    fn a_declared_refusal_routes_4xx_answer_and_its_5xx_still_fail() {
        let mounted: Vec<(&str, &[&str])> =
            vec![("/api/browser/complete-order", &["POST"]), ("/api/browser/navigate", &["POST"])];
        let row = |shape: &str, ok, client_err, server_err| RouteOutcomeRow {
            method: "POST".into(),
            shape: shape.into(),
            n: ok + client_err + server_err,
            ok,
            client_err,
            server_err,
            ..Default::default()
        };
        let fails = |r: RouteOutcomeRow| {
            mounted_routes_answer(&[r], &mounted).into_iter().filter(|x| x.status == Status::Fail).count()
        };
        assert_eq!(fails(row("/api/browser/complete-order", 2, 12, 6)), 0, "the live 2/12/6 split answers");
        assert_eq!(fails(row("/api/browser/complete-order", 2, 0, 18)), 1, "5xx on a declared route still fail");
        assert_eq!(fails(row("/api/browser/navigate", 2, 12, 6)), 1, "an undeclared route's 4xx are not forgiven");
    }

    /// AF-1140: the approval hold on outbound mail is an answer; a 5xx is not.
    #[test]
    fn an_email_held_for_approval_is_an_answer() {
        let mounted: Vec<(&str, &[&str])> = vec![("/api/email/reply", &["POST"]), ("/api/email/send", &["POST"])];
        let row = |shape: &str, ok, client_err, server_err| RouteOutcomeRow {
            method: "POST".into(),
            shape: shape.into(),
            n: ok + client_err + server_err,
            ok,
            client_err,
            server_err,
            ..Default::default()
        };
        let fails = |r: RouteOutcomeRow| {
            mounted_routes_answer(&[r], &mounted).into_iter().filter(|x| x.status == Status::Fail).count()
        };
        assert_eq!(fails(row("/api/email/reply", 2, 21, 0)), 0, "the live 2/21/0 split is the owner's hold");
        assert_eq!(fails(row("/api/email/send", 2, 21, 0)), 0, "send has the same hold");
        assert_eq!(fails(row("/api/email/reply", 2, 0, 18)), 1, "5xx still fail");
    }

    /// A 503 FROM A DECLARED OPTIONAL DAEMON IS AN ANSWER (AMUX-4545).
    ///
    /// `GET /api/torrents` was filed three times over two days as a route that
    /// does not answer, on 46 of 46 5xx. Every one was a 503 from
    /// `aria2_down()`, which names the daemon and returns the exact command to
    /// start it. There was no change to the handler that could have cleared the
    /// invariant, and unmounting a working route to silence a check would have
    /// been worse: ethos rule 3, so the instrument moved.
    ///
    /// Three cells, because the exemption has to be able to be WRONG. It is
    /// scoped by route AND by status, and each half is pinned separately.
    #[test]
    fn a_declared_optional_daemon_being_down_is_not_a_route_failure() {
        let mounted: Vec<(&str, &[&str])> =
            vec![("/api/torrents", &["GET"]), ("/api/sql/run", &["GET"])];

        // 1. The live specimen: declared route, every 5xx a 503. Not a finding.
        let rs = mounted_routes_answer(
            &[RouteOutcomeRow {
                method: "GET".into(),
                shape: "/api/torrents".into(),
                n: 46,
                ok: 0,
                client_err: 0,
                server_err: 46,
                unavailable: 46,
                ..Default::default()
            }],
            &mounted,
        );
        assert!(
            !rs.iter().any(|r| r.status == Status::Fail),
            "a daemon nobody is required to run must not red the fleet: {rs:?}"
        );
        // PUBLISHED, NOT SWALLOWED. An exemption a reader cannot see is the
        // confident-zero shape this file exists to stop, so the pass arm has to
        // carry the fact and name the daemon.
        let dep = &rs[0].evidence["dependency_down"];
        assert_eq!(
            dep[0]["route"],
            serde_json::json!("GET /api/torrents"),
            "{dep}"
        );
        assert_eq!(dep[0]["daemon"], serde_json::json!("aria2c"), "{dep}");
        assert_eq!(dep[0]["unavailable_503"], serde_json::json!(46), "{dep}");

        // 2. SCOPED BY STATUS. The same declared route returning 500s is a real
        //    failure and must still be reported — otherwise the exemption is a
        //    blanket amnesty for one path rather than a statement about 503.
        let rs = mounted_routes_answer(
            &[RouteOutcomeRow {
                method: "GET".into(),
                shape: "/api/torrents".into(),
                n: 46,
                ok: 0,
                client_err: 0,
                server_err: 46,
                unavailable: 0,
                ..Default::default()
            }],
            &mounted,
        );
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "a declared route can still BREAK, and a 500 is not a 503: {rs:?}"
        );

        // 3. SCOPED BY ROUTE. An undeclared route answering only 503 still
        //    fails: `board.rs` returning 503 means the store is unreachable,
        //    which is exactly the fault this invariant should keep catching.
        let rs = mounted_routes_answer(
            &[RouteOutcomeRow {
                method: "GET".into(),
                shape: "/api/sql/run".into(),
                n: 46,
                ok: 0,
                client_err: 0,
                server_err: 46,
                unavailable: 46,
                ..Default::default()
            }],
            &mounted,
        );
        assert!(
            rs.iter().any(|r| r.status == Status::Fail),
            "503 is not blanket-exempt, only declared optional daemons are: {rs:?}"
        );
    }

    /// AMUX-4753. A 3xx is the route ANSWERING, and counting only 2xx made this
    /// check punish the fix: ship a route whose right behaviour is a redirect
    /// and the invariant fails forever, because every call increments `n` and
    /// none increments `ok`.
    ///
    /// The control is the leg that keeps it from being "3xx is always fine": a
    /// shape with the same n and no 3xx at all still fails.
    #[test]
    fn a_route_that_redirects_is_answering_and_one_that_only_refuses_is_not() {
        let mounted: Vec<(&str, &[&str])> = vec![("/api/legacy/thing", &["GET"])];
        let redirecting = RouteOutcomeRow {
            method: "GET".into(),
            shape: "/api/legacy/thing".into(),
            n: 40,
            ok: 0,
            redirect: 40,
            ..Default::default()
        };
        let rs = mounted_routes_answer(std::slice::from_ref(&redirecting), &mounted);
        assert!(
            !rs.iter().any(|r| r.status == Status::Fail),
            "40 of 40 redirects is a route answering, not a route failing: {rs:?}"
        );

        // THE CONTROL. Same route, same n, zero 3xx: still a finding.
        let refusing = RouteOutcomeRow {
            redirect: 0,
            client_err: 40,
            ..redirecting.clone()
        };
        let rs = mounted_routes_answer(&[refusing], &mounted);
        assert_eq!(
            rs.iter().filter(|r| r.status == Status::Fail).count(),
            1,
            "with the redirects removed the same shape must still fail: {rs:?}"
        );
        let fail = rs.iter().find(|r| r.status == Status::Fail).unwrap();
        assert!(
            fail.observed.contains("0 3xx"),
            "the 3xx column must be published beside the count so a reader can tell \
             which kind of answer was missing: {}",
            fail.observed
        );
    }

    /// AMUX-4753. The window is fourteen days, so a burst on day one holds a
    /// shape failing for the remaining thirteen and nothing dilutes it once the
    /// client that produced it stops calling. Without an age beside the verdict
    /// a reader cannot tell that from a live fault, and AMUX-4674 read exactly
    /// this shape as "has not self-healed".
    #[test]
    fn a_finding_says_how_old_its_newest_call_is_and_says_when_it_does_not_know() {
        let mounted: Vec<(&str, &[&str])> = vec![("/api/board-lifecycle", &["GET"])];
        let stale = RouteOutcomeRow {
            method: "GET".into(),
            shape: "/api/board-lifecycle".into(),
            n: 12,
            ok: 0,
            client_err: 12,
            // Two days back, the real specimen's own age when this was written.
            last_seen: Some(crate::config::now_f64() - 2.0 * 86400.0),
            ..Default::default()
        };
        let rs = mounted_routes_answer(std::slice::from_ref(&stale), &mounted);
        let fail = rs
            .iter()
            .find(|r| r.status == Status::Fail)
            .expect("still a finding");
        let age = fail.evidence["detail"]["last_seen_age_h"]
            .as_f64()
            .expect("an age");
        assert!((47.0..=49.0).contains(&age), "expected ~48h, got {age}");
        // "last CALLED", not "last failed": the number is the newest call in the
        // group whatever its status. The verb is load-bearing — without it the
        // age reads as the age of the FAILURE, which is a different fact and the
        // one a reader would act on.
        assert!(
            fail.observed.contains("last called 48h ago"),
            "the age belongs in the sentence a reader sees, and it has to say what \
             it is the age OF: {}",
            fail.observed
        );

        // NOT MEASURED IS NOT "JUST NOW". A producer that supplies no recency
        // must publish null rather than an age derived from a zero timestamp,
        // which would render as decades and read as a measurement.
        let unknown = RouteOutcomeRow {
            last_seen: None,
            ..stale
        };
        let rs = mounted_routes_answer(&[unknown], &mounted);
        let fail = rs
            .iter()
            .find(|r| r.status == Status::Fail)
            .expect("still a finding");
        assert!(
            fail.evidence["detail"]["last_seen_age_h"].is_null(),
            "an unmeasured recency must be null: {}",
            fail.evidence
        );
        assert!(
            !fail.observed.contains("ago"),
            "with no recency measured the sentence must not claim one: {}",
            fail.observed
        );
    }

    #[test]
    fn a_mounted_route_that_never_answers_is_reported_and_a_healthy_one_is_not() {
        let mounted: Vec<(&str, &[&str])> = vec![
            ("/api/workers/{id}", &["GET", "PATCH", "DELETE"]),
            ("/api/workers/{id}/send", &["POST"]),
        ];
        let rows = vec![
            // The live specimen: mounted, called 15 times, answered 0.
            RouteOutcomeRow {
                method: "GET".into(),
                shape: "/api/workers/{id}".into(),
                n: 15,
                ok: 0,
                client_err: 15,
                server_err: 0,
                unavailable: 0,
                ..Default::default()
            },
            // ARM 2 — a HEALTHY mounted route. Without this the check could
            // flag everything and still pass arm 1.
            RouteOutcomeRow {
                method: "POST".into(),
                shape: "/api/workers/{id}/send".into(),
                n: 4368,
                ok: 4006,
                client_err: 300,
                server_err: 62,
                unavailable: 0,
                ..Default::default()
            },
            // Below the threshold: judged on nothing, so reported as nothing.
            RouteOutcomeRow {
                method: "GET".into(),
                shape: "/api/workers/{id}".into(),
                n: 0,
                ok: 0,
                client_err: 0,
                server_err: 0,
                unavailable: 0,
                ..Default::default()
            },
            // UNMOUNTED and failing: a client guessing a URL. /api/logs/analyze
            // already reports these as 404 groups with nearest_routes, and this
            // check must not double-file them.
            RouteOutcomeRow {
                method: "GET".into(),
                shape: "/api/stripe/status".into(),
                n: 430,
                ok: 0,
                client_err: 430,
                server_err: 0,
                unavailable: 0,
                ..Default::default()
            },
        ];
        let rs = mounted_routes_answer(&rows, &mounted);
        let fails: Vec<_> = rs.iter().filter(|r| r.status == Status::Fail).collect();
        assert_eq!(
            fails.len(),
            1,
            "expected exactly the mounted-and-dead route, got {:?}",
            fails.iter().map(|r| &r.entity_key).collect::<Vec<_>>()
        );
        assert_eq!(fails[0].entity_key, "GET /api/workers/{id}");
        assert!(fails[0].observed.contains("0/15"), "{}", fails[0].observed);
        assert!(
            !rs.iter().any(|r| r.entity_key.contains("/send")),
            "a mounted route answering 4006/4368 must not be reported"
        );
        assert!(
            !rs.iter().any(|r| r.entity_key.contains("stripe")),
            "an UNMOUNTED failing path is a client guessing a URL, not this check's finding"
        );

        // ARM 3 — the caveat must SHIP, not live in a doc comment. A pass here
        // means "nothing failed loudly enough, often enough, with a status",
        // and a reader who cannot see that will read it as "every route answers".
        let clean = mounted_routes_answer(
            &[RouteOutcomeRow {
                method: "POST".into(),
                shape: "/api/workers/{id}/send".into(),
                n: 4368,
                ok: 4006,
                client_err: 300,
                server_err: 62,
                unavailable: 0,
                ..Default::default()
            }],
            &mounted,
        );
        assert_eq!(clean.len(), 1);
        assert_eq!(clean[0].status, Status::Pass);
        let ev = &clean[0].evidence;
        assert_eq!(ev["measured"], true);
        assert_eq!(
            ev["n_considered"], 1,
            "a zero finding is only readable beside its population"
        );
        // The COUNT is pinned on purpose, so growing the list is a decision
        // somebody makes rather than a line that slips in. It grew to 5 when the
        // refusal-shaped spot was added, to 6 for the optional-daemon 503
        // (AMUX-4545), and to 7 for the window's inability to self-heal
        // (AMUX-4753); this assertion is what made each one visible instead of
        // silent, and it caught the sixth and the seventh on the first run.
        assert_eq!(
            ev["blind_spots"].as_array().map(|a| a.len()),
            Some(7),
            "all seven blind spots ship with every result"
        );
        assert!(
            ev["blind_spots"].to_string().contains("DOES NOT SELF-HEAL"),
            "a reader deciding whether a finding is live needs to be told the window \
                 holds an old burst"
        );
        assert!(
            ev["blind_spots"].to_string().contains("error body"),
            "the status-only blind spot is the one most likely to be forgotten"
        );
        assert!(
            ev["blind_spots"]
                .to_string()
                .contains("CORRECT answer is a refusal"),
            "a working authorization gate reads as 0% 2xx and must be named as a blind spot"
        );
        assert!(
            ev["blind_spots"].to_string().contains("OPTIONAL daemon"),
            "a 503 from a daemon nobody must run is an answer, and the exemption has to be \
                 legible to whoever reads a pass"
        );
        // The exemption's OWN population, beside the pass. An empty list here
        // and a missing key are different facts, and only one of them means
        // "every declared daemon is up".
        assert!(
            ev["dependency_down"].is_array(),
            "the exemption must publish its population, including as an empty list: {ev}"
        );

        // ARM 4 — an empty log is UNKNOWN, never a pass. This is the trap
        // route.callers_have_routes already guards: a probe that could not run
        // reports the same silence as a clean fleet.
        let none = mounted_routes_answer(&[], &mounted);
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].status, Status::Unknown);
        assert!(
            none[0].observed.contains("did not run"),
            "{}",
            none[0].observed
        );
    }

    /// AF-137 both directions: unowned auto-filed cards must go RED naming
    /// the count and the remedy (215 accumulated silently while both halves
    /// reported success); zero unowned must pass, or the check becomes the
    /// permanent-red that trains skimming.
    #[test]
    fn unowned_autofix_cards_fail_the_dispatchability_check() {
        let ok = autofix_cards_are_dispatchable(0, &[]);
        assert_eq!(ok[0].status, Status::Pass, "{ok:?}");
        let bad = autofix_cards_are_dispatchable(215, &["AMUX-2872".into(), "AMUX-3447".into()]);
        assert_eq!(bad[0].status, Status::Fail);
        assert!(bad[0].observed.contains("215"), "{}", bad[0].observed);
        assert!(
            bad[0].observed.contains("AMUX_AUTOFIX_SESSION"),
            "names the remedy: {}",
            bad[0].observed
        );
        assert!(
            bad[0].observed.contains("AMUX-2872"),
            "names examples: {}",
            bad[0].observed
        );
        assert!(
            bad[0].observed.contains("do NOT bulk-assign"),
            "carries the migration-event caution: {}",
            bad[0].observed
        );
    }

    /// mixpeek-dev 2026-11-24: a missing tenant gate is a Fail naming the remedy,
    /// never the Unknown a missing guard reads as; a non-executable one fails;
    /// the committed bytes pass and older bytes drift.
    #[test]
    fn a_missing_tenant_gate_fails_loudly() {
        let src = "#!/usr/bin/env bash\necho gate\n";
        let missing = tenant_gate_installed(
            src,
            Some(src),
            Some(src),
            Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            None,
        );
        assert_eq!(missing[0].invariant_id, "hooks.tenant_gate_installed");
        assert_eq!(missing[0].status, Status::Fail, "{:?}", missing[0]);
        assert!(missing[0].observed.contains("install -m 755 scripts/tenant-gate.sh"), "{}", missing[0].observed);
        let noexec = tenant_gate_installed(src, Some(src), Some(src), Ok(src.into()), Some(false));
        assert_eq!(noexec[0].status, Status::Fail);
        assert!(noexec[0].observed.contains("not executable"));
        let ok = tenant_gate_installed(src, Some(src), Some(src), Ok(src.into()), Some(true));
        assert_eq!(ok[0].status, Status::Pass);
        let old = tenant_gate_installed(src, Some(src), Some(src), Ok("# older\n".into()), Some(true));
        assert_eq!(old[0].status, Status::Fail);
    }

    /// AMUX-3033: an identical runtime guard passes, a hand-edit is DETECTED as a
    /// Fail (the whole point — an unreviewed fleet-wide edit must not hide), and
    /// an unreadable runtime (a container that never installed it) is Unknown,
    /// not a false pass.
    #[test]
    fn shared_guard_drift_is_detected() {
        let committed = "#!/usr/bin/env python3\n# canonical guard source\n";
        let same = installed_script_matches_committed(
            &GIT_SHARED_GUARD,
            committed,
            Some(committed),
            Some(committed),
            Ok(committed.into()),
        );
        assert_eq!(
            same[0].status,
            Status::Pass,
            "identical must pass: {same:?}"
        );

        // AF-132, THE false-fire cell: runtime matches HEAD while the BAKED
        // source is stale (a script-only commit landed; no rebuild happened).
        // This is the healthy state, and the old build-time comparison called
        // it "an unreviewed hand-edit" with a remedy that reproduced the same
        // bytes. Must PASS.
        let stale_baked = installed_script_matches_committed(
            &GIT_SHARED_GUARD,
            "# OLD baked source from the running binary's commit\n",
            Some(committed),
            Some(committed),
            Ok(committed.into()),
        );
        assert_eq!(
            stale_baked[0].status,
            Status::Pass,
            "runtime == HEAD is healthy whatever the binary baked: {stale_baked:?}"
        );

        // Runtime matches an UNCOMMITTED worktree edit: a real warn, but a
        // DIFFERENT claim from a hand-edit — the remedy is committing the
        // tracked source, not reinstalling.
        let uncommitted = committed.to_string() + "# staged but not committed\n";
        // AF-1160: a clean file at a lagging HEAD is not an edit, so it reaches
        // the check as no worktree copy and reads as a stale install.
        let lagging = "old bytes".to_string();
        assert_eq!(uncommitted_edit(lagging.clone(), Some("old bytes")), None);
        assert_eq!(uncommitted_edit(lagging.clone(), Some("other")), Some(lagging.clone()));
        assert_eq!(uncommitted_edit(lagging.clone(), None), Some(lagging));
        let wt = installed_script_matches_committed(
            &GIT_SHARED_GUARD,
            committed,
            Some(committed),
            Some(&uncommitted),
            Ok(uncommitted.clone()),
        );
        assert_eq!(wt[0].status, Status::Fail);
        assert!(wt[0].observed.contains("UNCOMMITTED"), "{}", wt[0].observed);
        assert!(!wt[0].observed.contains("hand-edit"), "{}", wt[0].observed);

        let drifted = installed_script_matches_committed(
            &GIT_SHARED_GUARD,
            committed,
            Some(committed),
            Some(committed),
            Ok(committed.to_string() + "# HAND EDIT\n"),
        );
        assert_eq!(
            drifted[0].status,
            Status::Fail,
            "a hand-edit must fail: {drifted:?}"
        );
        assert!(
            drifted[0].observed.contains("DRIFTED"),
            "{}",
            drifted[0].observed
        );

        // No repo reachable (cloud): baked fallback must HEDGE — a mismatch
        // there cannot distinguish a hand-edit from a binary predating a
        // legitimate script commit, and must say so with this binary's commit.
        let hedged = installed_script_matches_committed(
            &GIT_SHARED_GUARD,
            committed,
            None,
            None,
            Ok(committed.to_string() + "# newer legit commit\n"),
        );
        assert_eq!(hedged[0].status, Status::Fail);
        assert!(
            hedged[0].observed.contains("predates"),
            "{}",
            hedged[0].observed
        );
        assert!(
            !hedged[0].observed.contains("unreviewed hand-edit"),
            "the no-repo fallback must not ASSERT a hand-edit: {}",
            hedged[0].observed
        );

        let missing = installed_script_matches_committed(
            &GIT_SHARED_GUARD,
            committed,
            Some(committed),
            Some(committed),
            Err("No such file (os error 2)".into()),
        );
        assert_eq!(
            missing[0].status,
            Status::Unknown,
            "unreadable is Unknown not pass: {missing:?}"
        );

        // The generalisation must not have silently renamed the ids consumers
        // match on, and the two specs must not collide onto one id.
        assert_eq!(same[0].invariant_id, "hooks.shared_guard_matches_committed");
        let rep = installed_script_matches_committed(
            &REPORT_HOOK,
            committed,
            Some(committed),
            Some(committed),
            Ok(committed.into()),
        );
        assert_eq!(rep[0].invariant_id, "hooks.report_hook_matches_committed");
        let read_guard = installed_script_matches_committed(
            &LARGE_READ_GUARD,
            committed,
            Some(committed),
            Some(committed),
            Ok(committed.into()),
        );
        assert_eq!(
            read_guard[0].invariant_id,
            "hooks.large_read_guard_matches_committed"
        );
        let boundary = installed_script_matches_committed(
            &BOUNDARY_GUARD,
            committed,
            Some(committed),
            Some(committed),
            Ok("# an older guard\n".into()),
        );
        assert_eq!(boundary[0].invariant_id, "hooks.boundary_guard_matches_committed");
        assert_ne!(boundary[0].status, Status::Pass, "an older installed boundary guard is not a pass");
        // AF-1129: an installed push hook that missed a landed change.
        let push = installed_script_matches_committed(
            &PRE_PUSH_HOOK,
            committed,
            Some(committed),
            Some(committed),
            Ok("# an older hook\n".into()),
        );
        assert_eq!(push[0].invariant_id, "hooks.pre_push_matches_committed");
        assert_ne!(push[0].status, Status::Pass, "an older installed pre-push hook is not a pass");
        // ...and the prose must follow the spec, not stay hardcoded to the guard.
        let rep_drift = installed_script_matches_committed(
            &REPORT_HOOK,
            committed,
            Some(committed),
            Some(committed),
            Ok(committed.to_string() + "x"),
        );
        assert!(
            rep_drift[0]
                .observed
                .contains("scripts/hooks/hook-report.sh"),
            "report-hook drift must name ITS OWN source, not the guard's: {}",
            rep_drift[0].observed
        );
    }

    /// AF-67. The healthy value is structurally ZERO, so this needs no tuned
    /// threshold — which is the point of picking reports over "unattributed
    /// writes" generally (those are legitimately non-zero forever: the dashboard
    /// and the PWA have no session).
    #[test]
    fn an_unattributed_session_report_is_a_failure_and_zero_is_a_pass() {
        // The live specimen: 0 of 1,652 attributed across 12h (AF-67).
        let bad = reports_are_attributed(1652, 1652);
        assert_eq!(
            bad[0].status,
            Status::Fail,
            "100% unattributed must fail: {bad:?}"
        );
        assert!(bad[0].observed.contains("100.0%"), "{}", bad[0].observed);
        assert!(
            bad[0].observed.contains("SESSION START"),
            "must name why it cannot be fixed live"
        );

        // A partially-recycled fleet still fails, so the breach tracks uptake
        // rather than flipping only at the very end.
        assert_eq!(reports_are_attributed(100, 3)[0].status, Status::Fail);

        // Full uptake passes — this clearing IS AMUX-2936 landing.
        let good = reports_are_attributed(100, 0);
        assert_eq!(
            good[0].status,
            Status::Pass,
            "zero unattributed must pass: {good:?}"
        );

        // No reports at all is the control plane being DOWN, not health.
        assert_eq!(reports_are_attributed(0, 0)[0].status, Status::Unknown);
    }

    /// AMUX-4783: [`CANONICAL_REPORT_HOOKS`] and the installer's `canonical()`
    /// are one fact, so they are compared rather than trusted.
    ///
    /// This is the check that was missing when it mattered. AMUX-4723 added
    /// `Notification` to the installer and nothing required the invariant's copy
    /// to follow, so for three days the check could not see the event whose
    /// absence it existed to catch, and once the hook WAS installed it began
    /// failing in production on a correct configuration. Both directions are
    /// asserted, because each catches a different drift: an event added to the
    /// installer and not here goes unchecked, and one removed there but left
    /// here fails every correctly-configured box.
    ///
    /// `include_str!` reads the installer AT BUILD TIME, so this cannot quietly
    /// pass because the repo was absent — the crate would not compile.
    #[test]
    fn canonical_report_hooks_match_the_installer() {
        const INSTALLER: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/hooks/install-claude-status-hooks.py"
        ));
        // `canonical()` only — `canonical_read_guard()` below it wires a
        // different script and must not be swept in.
        let body = INSTALLER
            .split_once("def canonical(")
            .expect("installer must define canonical()")
            .1;
        let body = body
            .split_once("\ndef ")
            .map(|(head, _)| head)
            .unwrap_or(body);
        let re = regex::Regex::new(r#""(\w+)": group\(f"\{base\} ([^"]+)""#).unwrap();
        let from_installer: Vec<(String, String)> = re
            .captures_iter(body)
            .map(|c| (c[1].to_string(), c[2].to_string()))
            .collect();
        assert!(
            from_installer.len() >= 7,
            "parsed {} entries from canonical(); the regex has stopped matching the installer, \
             which would make this test vacuous: {from_installer:?}",
            from_installer.len()
        );
        let ours: Vec<(String, String)> = CANONICAL_REPORT_HOOKS
            .iter()
            .map(|(e, a)| (e.to_string(), a.to_string()))
            .collect();
        let mut a = from_installer.clone();
        let mut b = ours.clone();
        a.sort();
        b.sort();
        assert_eq!(
            a, b,
            "CANONICAL_REPORT_HOOKS has drifted from install-claude-status-hooks.py's canonical(). \
             installer={from_installer:?} invariant={ours:?}"
        );
    }

    fn ent(event: &str, command: &str, matcher: Option<&str>) -> ReportHookEntry {
        ReportHookEntry {
            event: event.into(),
            command: command.into(),
            matcher: matcher.map(String::from),
        }
    }

    /// AMUX-2936. The load-bearing case is `the_incident`: the sha check above
    /// passes throughout the real regression, so this is the leg that has to
    /// fail on it. Built from the ACTUAL settings.json shape found on 2026-08-15
    /// — an inline curl posting `{state,source}` — not from a convenient
    /// fixture, because the convenient fixture is convenient precisely by
    /// lacking the property that made the incident.
    #[test]
    fn report_hook_wiring_faults_are_detected() {
        const GOOD: &str = r#"bash "$HOME/.amux/hook-report.sh" idle stop-hook"#;
        const INLINE: &str = r#"curl -sk -m 3 -X POST -H 'Content-Type: application/json' -d "{\"state\":\"idle\",\"source\":\"stop-hook\"}" "$AMUX_URL/api/sessions/$AMUX_SESSION/report""#;

        // Built FROM the canonical list, so adding an eighth hook cannot leave
        // this fixture behind the way the six-entry literal did. `ent` takes
        // a matcher only for tool events, which is the same rule the check
        // applies.
        let wired_entry = |(event, args): &(&str, &str)| {
            let matcher = matches!(*event, "PreToolUse" | "PostToolUse").then_some(".*");
            ent(
                event,
                &format!(r#"bash "$HOME/.amux/hook-report.sh" {args}"#),
                matcher,
            )
        };
        let healthy =
            report_hooks_wired(Ok(CANONICAL_REPORT_HOOKS.iter().map(wired_entry).collect()));
        assert_eq!(
            healthy[0].status,
            Status::Pass,
            "correct wiring must pass: {healthy:?}"
        );

        // AMUX-4783, THE HISTORICAL SHAPE. Exactly the six hooks this fixture
        // used to assert as healthy, which is what the box ran while
        // `Notification` was absent and `blocked` had been reported 0 times
        // ever. The old six-entry required list could only PASS on it: a check
        // cannot notice the absence of an event it has never heard of.
        let without_notification: Vec<_> = CANONICAL_REPORT_HOOKS
            .iter()
            .filter(|(event, _)| *event != "Notification")
            .map(wired_entry)
            .collect();
        let missing_producer = report_hooks_wired(Ok(without_notification));
        assert_eq!(
            missing_producer[0].status,
            Status::Fail,
            "settings without Notification leaves `blocked` with no producer: {missing_producer:?}"
        );
        assert!(
            missing_producer[0].observed.contains("Notification"),
            "the refusal must NAME the missing event: {}",
            missing_producer[0].observed
        );

        let the_incident = report_hooks_wired(Ok(vec![
            ent("Stop", INLINE, None),
            ent("UserPromptSubmit", INLINE, None),
            ent("PostToolUse", INLINE, Some(".*")),
        ]));
        assert_eq!(
            the_incident[0].status,
            Status::Fail,
            "THE incident (settings.json pointing at inline one-liners, hook-report.sh itself \
             untouched) must fail — this is the case the sha check cannot see: {the_incident:?}"
        );
        assert_eq!(
            the_incident[0].observed.matches("does not invoke").count(),
            3,
            "all three forked entries must be named, not just the first: {}",
            the_incident[0].observed
        );

        // AMUX-2538's trap: correctly wired, still inert. `"*"` is not a regex,
        // and a tool event with no matcher is ignored outright.
        let bad_matcher = report_hooks_wired(Ok(vec![ent("PostToolUse", GOOD, Some("*"))]));
        assert_eq!(
            bad_matcher[0].status,
            Status::Fail,
            "\"*\" is not a regex: {bad_matcher:?}"
        );
        assert!(
            bad_matcher[0].observed.contains("inert"),
            "{}",
            bad_matcher[0].observed
        );

        let no_matcher = report_hooks_wired(Ok(vec![ent("PostToolUse", GOOD, None)]));
        assert_eq!(
            no_matcher[0].status,
            Status::Fail,
            "tool event needs a matcher: {no_matcher:?}"
        );

        // A lifecycle event legitimately has no matcher, but one event cannot
        // stand in for the other four. This was the vacuous PASS in the live
        // incident: Stop was correct while activation/subagents were unwired.
        let lifecycle = report_hooks_wired(Ok(vec![ent("Stop", GOOD, None)]));
        assert_eq!(
            lifecycle[0].status,
            Status::Fail,
            "Stop-only must fail: {lifecycle:?}"
        );
        assert!(lifecycle[0].observed.contains("SubagentStart"));

        // Absence and unreadability are Unknown, never a false pass.
        assert_eq!(report_hooks_wired(Ok(vec![]))[0].status, Status::Unknown);
        assert_eq!(
            report_hooks_wired(Err("no such file".into()))[0].status,
            Status::Unknown
        );

        // Evidence must carry the fork's command head for a FAILING row and
        // withhold it otherwise — the head is what identifies which of the three
        // implementations is wired, and dumping every command would put a user's
        // settings file into an API response.
        assert!(the_incident[0].evidence["entries"][0]["command_head"].is_string());
        assert!(healthy[0].evidence["entries"][0]["command_head"].is_null());
    }

    #[test]
    fn large_read_hook_wiring_catches_dark_duplicate_and_overbroad_routes() {
        let healthy = large_read_hooks_wired(Ok(vec![
            ent(
                "PreToolUse",
                r#"python3 "$HOME/.amux/hooks/large-read-guard.py""#,
                Some("Read"),
            ),
            ent(
                "PreToolUse",
                r#"python3 "$HOME/.amux/hooks/large-read-guard.py""#,
                Some("Bash"),
            ),
        ]));
        assert_eq!(
            healthy[0].status,
            Status::Pass,
            "canonical wiring must pass: {healthy:?}"
        );

        let dark = large_read_hooks_wired(Ok(vec![ent(
            "PreToolUse",
            r#"python3 "$HOME/.amux/hooks/large-read-guard.py""#,
            Some("Read"),
        )]));
        assert_eq!(
            dark[0].status,
            Status::Fail,
            "missing Bash bypass coverage must fail"
        );
        assert!(dark[0].observed.contains("Bash must invoke"));

        let duplicate = large_read_hooks_wired(Ok(vec![
            ent(
                "PreToolUse",
                "python3 large-read-guard.py",
                Some("Read|Bash"),
            ),
            ent("PreToolUse", "python3 large-read-guard.py", Some("Bash")),
        ]));
        assert_eq!(
            duplicate[0].status,
            Status::Fail,
            "double execution must fail"
        );
        assert!(duplicate[0]
            .observed
            .contains("Bash must invoke the router exactly once"));

        let overbroad = large_read_hooks_wired(Ok(vec![ent(
            "PreToolUse",
            "python3 large-read-guard.py",
            Some(".*"),
        )]));
        assert_eq!(
            overbroad[0].status,
            Status::Fail,
            "an all-tools filesystem probe is noise"
        );
        assert!(overbroad[0].observed.contains("unrelated tools"));

        assert_eq!(
            large_read_hooks_wired(Ok(vec![]))[0].status,
            Status::Unknown
        );
        assert_eq!(
            large_read_hooks_wired(Err("missing settings".into()))[0].status,
            Status::Unknown
        );
    }

    /// AMUX-3397 cells, built from the real incident artifact. The specimen
    /// panic file at 2.7 days must FAIL inside the 7-day dwell and PASS (with
    /// its entity, so the incident resolves) once the window shrinks past it.
    #[test]
    fn the_0819_panic_specimen_fails_inside_the_dwell_and_heals_past_it() {
        let specimen = vec![(
            "panic-base+socd-2026-08-19-210001.panic".to_string(),
            2.7 * 86400.0,
        )];

        // A FIXED clock, so the heal epoch below is an exact equality rather
        // than a tolerance around whatever the test machine's clock said.
        const NOW: f64 = 1_787_500_000.0;

        let fresh = no_fresh_kernel_panic(&specimen, 7.0 * 86400.0, NOW);
        assert_eq!(fresh[0].status, Status::Fail, "{:?}", fresh[0]);
        assert_eq!(
            fresh[0].entity_key,
            "panic-base+socd-2026-08-19-210001.panic"
        );
        assert!(
            fresh[0].observed.contains("AMUX-3396"),
            "{:?}",
            fresh[0].observed
        );

        // AMUX-3645: the dwell is DECLARED, so a consumer can tell "held red on
        // purpose until Tuesday" from "a fault that is getting worse". The
        // artifact is 2.7d old inside a 7d window, so it ages out 4.3d from now.
        let declared = crate::invariants::heals_at_of(&fresh[0].evidence)
            .expect("a dwell-window failure must declare when it heals");
        assert!(
            (declared - (NOW + 4.3 * 86400.0)).abs() < 1.0,
            "heal epoch is now - age + window: got {declared}, want {}",
            NOW + 4.3 * 86400.0
        );
        // It must survive ALONGSIDE the diagnostic evidence, not replace it —
        // trading the causal slice for the label would be the worse bargain.
        assert_eq!(
            fresh[0].evidence["file"],
            "panic-base+socd-2026-08-19-210001.panic"
        );

        // Past the window the SAME entity gets an explicit pass — that is
        // what resolves the incident row; a bare pass would leave it open
        // forever (the store resolves on matching (invariant, entity)).
        let aged = no_fresh_kernel_panic(&specimen, 2.0 * 86400.0, NOW);
        assert_eq!(aged[0].status, Status::Pass);
        assert_eq!(
            aged[0].entity_key,
            "panic-base+socd-2026-08-19-210001.panic"
        );
        // A PASS declares nothing: `heals_at` is a property of a live dwell,
        // and leaving it on the healed result would park a card for a
        // condition that is already gone.
        assert_eq!(
            crate::invariants::heals_at_of(&aged[0].evidence),
            None,
            "{:?}",
            aged[0]
        );

        // No artifacts at all: a bare pass so the check reads alive.
        assert_eq!(
            no_fresh_kernel_panic(&[], 7.0 * 86400.0, NOW)[0].status,
            Status::Pass
        );
    }

    /// AF-1683 (#505): the fseventsd specimen fails by name with its remedy,
    /// a cleared holder heals by name, and no sample is unknown, never a pass.
    #[test]
    fn a_system_daemon_hoarding_ram_fails_by_name_and_clears_by_name() {
        use crate::runtime_jobs::host_guard::{ClearedHolder, MemoryHolder, MemoryHolders};
        let hog = MemoryHolder {
            pid: 412, name: "fseventsd".into(), command: "/usr/sbin/fseventsd".into(), kind: "system".into(), worker: None,
            footprint_mb: 75776.0, resident_mb: 9728.0, compressed_mb: 66560.0, share_of_ram: 0.771, held_over_share_s: Some(3700),
        };
        let mut m = MemoryHolders {
            measured: true, why_unmeasured: None, n_considered: 20, source: "top".into(), ram_total_mb: Some(98304.0),
            holders: vec![hog.clone()], largest: None, hogs: vec![hog], cleared: vec![], hog_share: 0.25, hog_secs: 3600,
            sample_ms: 900, sampled_at: 1,
        };
        let r = host_no_process_hoards_memory(Some(&m));
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!((r[0].status, r[0].entity_key.as_str()), (Status::Fail, "fseventsd:412"));
        assert!(r[0].observed.contains("fseventsd (the system, not a worker) has held a 74.0 GB footprint")
            && r[0].observed.contains("reboot") && r[0].observed.contains("owner"), "{}", r[0].observed);
        m.hogs.clear();
        m.cleared = vec![ClearedHolder { key: "fseventsd:412".into(), cleared_at: 2 }];
        let r = host_no_process_hoards_memory(Some(&m));
        assert!(r.iter().any(|x| x.status == Status::Pass && x.entity_key == "fseventsd:412"), "{r:?}");
        assert!(r.iter().all(|x| x.status == Status::Pass));
        assert_eq!(host_no_process_hoards_memory(None)[0].status, Status::Unknown);
        m.measured = false;
        assert_eq!(host_no_process_hoards_memory(Some(&m))[0].status, Status::Unknown);
    }

    /// The pressure check carries the kernel's verdict: only critical fails,
    /// warn stays a pass (this box visits warn under normal load), and an
    /// unmeasurable platform is unknown, NOT a pass.
    #[test]
    fn only_critical_pressure_fails_and_unmeasurable_is_unknown_not_pass() {
        let crit = host_memory_not_critical(Some(4), Some(30000.0), Some(32768.0));
        assert_eq!(crit[0].status, Status::Fail, "{:?}", crit[0]);
        assert!(
            crit[0].observed.contains("CRITICAL"),
            "{:?}",
            crit[0].observed
        );

        assert_eq!(
            host_memory_not_critical(Some(1), Some(0.0), Some(0.0))[0].status,
            Status::Pass
        );
        assert_eq!(
            host_memory_not_critical(Some(2), Some(9000.0), Some(16384.0))[0].status,
            Status::Pass
        );

        let unk = host_memory_not_critical(None, None, None);
        assert_eq!(unk[0].status, Status::Unknown, "{:?}", unk[0]);
    }

    /// AMUX-3489 cells. The incident specimen (8M rows) must FAIL with the
    /// numbers in the observed text; the post-retention steady state passes.
    #[test]
    fn result_log_within_budget_passes_and_the_incident_specimen_fails() {
        let ok = result_log_bounded(50_000, 500_000, 3000.0);
        assert_eq!(ok[0].status, Status::Pass);

        let bad = result_log_bounded(7_993_107, 500_000, 604_800.0);
        assert_eq!(bad[0].status, Status::Fail, "{:?}", bad[0]);
        assert!(bad[0].observed.contains("7993107"), "{:?}", bad[0].observed);
        assert_eq!(bad[0].evidence["budget"], 500_000);

        // Exactly-at-budget is not an excursion.
        assert_eq!(
            result_log_bounded(500_000, 500_000, 1.0)[0].status,
            Status::Pass
        );
    }

    /// AF-184. The unit error is invisible in the code and glaring in the data,
    /// which is the whole reason this check reads the data.
    ///
    /// Both real incidents are cells here, in the two directions they happened:
    /// `interaction_log` (ms) read as seconds, which made a filter ~1000x too
    /// small and matched the entire table; and `_amux_request_log` (s) read as
    /// ms, which produced "496040 hours ago" and was one absurd value away from
    /// two cards filed against already-fixed bugs.
    #[test]
    fn a_ts_column_in_the_wrong_unit_is_named_with_the_reading_that_fits() {
        let now = 1_787_533_773.0;

        // Correct on both sides of the declaration: nothing to say but PASS.
        let ok = timestamp_units_are_what_readers_assume(
            &[
                ("_amux_request_log.ts".into(), Some(now - 1.0)),
                ("cmd_history.ts".into(), Some((now - 1.0) * 1000.0)),
            ],
            &[],
            now,
            0,
        );
        assert!(ok.iter().all(|r| r.status == Status::Pass), "{ok:?}");
        assert_eq!(
            ok.len(),
            2,
            "every declared column reports, not just the bad ones"
        );

        // A SECONDS column holding milliseconds. The failure must name
        // MILLISECONDS, because "out of range" sends the reader to the clock and
        // the fitting reading sends them to the one wrong line.
        let bad = timestamp_units_are_what_readers_assume(
            &[("_amux_request_log.ts".into(), Some(now * 1000.0))],
            &[],
            now,
            0,
        );
        assert_eq!(bad[0].status, Status::Fail, "{bad:?}");
        assert!(
            bad[0].observed.contains("MILLISECONDS"),
            "name the reading that fits: {:?}",
            bad[0].observed
        );

        // And the mirror, which is the incident from the other direction.
        let bad2 = timestamp_units_are_what_readers_assume(
            &[("cmd_history.ts".into(), Some(now))],
            &[],
            now,
            0,
        );
        assert_eq!(bad2[0].status, Status::Fail, "{bad2:?}");
        assert!(
            bad2[0].observed.contains("SECONDS"),
            "{:?}",
            bad2[0].observed
        );

        // AN EMPTY TABLE IS UNKNOWN, NOT PASS. An absence of evidence rendered
        // as green is the silence-reads-as-health failure, and it would hide a
        // wrong declaration on any table that has not been written to yet.
        let empty = timestamp_units_are_what_readers_assume(
            &[("token_ledger.ts".into(), None)],
            &[],
            now,
            0,
        );
        assert_eq!(empty[0].status, Status::Unknown, "{empty:?}");
        assert!(
            empty[0].observed.contains("is empty"),
            "an unbounded probe's None IS a claim the table is empty: {:?}",
            empty[0].observed
        );

        // AND A BOUNDED PROBE'S None IS A DIFFERENT CLAIM (AMUX-3836). Same
        // input, same Unknown verdict, different sentence: the caller sampled
        // the newest rows, so it did not learn that the table is empty and must
        // not say so. Reading "token_ledger.ts is empty" off a probe that only
        // looked at 5000 rows sends the reader to the schema for a fact nobody
        // measured.
        let sampled = timestamp_units_are_what_readers_assume(
            &[("token_ledger.ts".into(), None)],
            &[],
            now,
            5_000,
        );
        assert_eq!(sampled[0].status, Status::Unknown, "{sampled:?}");
        // The CLAIM form, not the substring: the bounded sentence ends by
        // disclaiming emptiness, so `contains("is empty")` matches its own
        // denial. Assert on "<name> is empty", which only the unbounded arm says.
        assert!(
            !sampled[0].observed.contains("token_ledger.ts is empty"),
            "a bounded probe must not claim the table is empty: {:?}",
            sampled[0].observed
        );
        assert!(
            sampled[0].observed.contains("newest 5000 rows"),
            "and it must say what it DID look at: {:?}",
            sampled[0].observed
        );

        // An UNDECLARED timestamp column fails. This is the half that keeps
        // working as the schema grows: a sixth table with a bare `ts` inherits
        // the trap silently, and only a check that goes red makes its author
        // state the unit.
        let undecl = timestamp_units_are_what_readers_assume(&[], &["new_table.ts".into()], now, 0);
        assert_eq!(undecl[0].status, Status::Fail, "{undecl:?}");
        assert!(
            undecl[0].entity_key.contains("new_table"),
            "{:?}",
            undecl[0]
        );

        // CONTROL ON THE WINDOW: it must be loose enough not to fire on ordinary
        // old rows, or the check becomes noise and stops being read. Ten years
        // back and a year ahead both pass under the correct unit.
        //
        // This also answers the false-failure amux warned about in review: a
        // recency-based detector would classify `interaction_log` UNKNOWN or
        // FAILED because its newest row is 5.5 days old. Under a ten-year window
        // 5.5 days is nowhere near the edge, and it cannot be, because the error
        // being detected is a factor of 1000 and the window is a factor of ~3600
        // wide. A table nobody has written to recently is still checkable.
        let oldrow = timestamp_units_are_what_readers_assume(
            &[(
                "_amux_request_log.ts".into(),
                Some(now - 86_400.0 * 3_000.0),
            )],
            &[],
            now,
            0,
        );
        assert_eq!(
            oldrow[0].status,
            Status::Pass,
            "a 3000-day-old row is old, not mis-united: {oldrow:?}"
        );
    }

    /// AMUX-3647: the assumption the latency exclusion rests on is CHECKED, and
    /// its three states stay distinguishable.
    ///
    /// The point of this cell is the third one. A violation count of zero and a
    /// column nobody writes produce the same number, and reporting both as a
    /// pass is how a check goes green by ceasing to be able to fail. The whole
    /// reason `ts < boot_at` is safe to compare on is a startup ORDER that a
    /// future edit could change silently, so "I could not tell" has to be its
    /// own answer.
    #[test]
    fn arrival_before_its_own_boot_is_a_failure_and_no_data_is_not_a_pass() {
        let clean = request_arrival_follows_boot(97_019, 0, 24.0);
        assert_eq!(clean[0].status, Status::Pass, "{clean:?}");

        let broken = request_arrival_follows_boot(97_019, 3, 24.0);
        assert_eq!(broken[0].status, Status::Fail, "{broken:?}");
        assert!(
            broken[0].observed.contains("spans_own_restart"),
            "the failure must name the code whose assumption just broke, or a reader gets a \
             count with no consequence attached: {broken:?}"
        );

        let blind = request_arrival_follows_boot(0, 0, 24.0);
        assert_eq!(
            blind[0].status,
            Status::Unknown,
            "zero violations out of zero observations is not evidence — it is the same number \
             a check that stopped running produces: {blind:?}"
        );
    }

    /// AF-184 REVIEW (amux): the declaration must cover timestamps, not one
    /// SPELLING of them.
    ///
    /// The first draft keyed on columns literally named `ts`. Measured against
    /// the live schema afterwards: 44 numeric timestamp columns exist and the
    /// `ts` spelling covers only 15 of them. Five columns are milliseconds and
    /// TWO of those five are `_at`-named, so the narrow filter was blind to 40%
    /// of the exact thing the check exists to catch. That is the rule-1
    /// exemption shape, where narrowing does not make a thing cheap, it makes it
    /// invisible, and it was caught in review rather than by the check.
    ///
    /// The first draft of THIS cell then asserted "three of the five", which is
    /// wrong, and it failed against correct code until I recounted. Left in the
    /// history rather than tidied away: a red test on code you just verified
    /// means the instrument is the candidate before the code is.
    ///
    /// Pinned here so a future narrowing of the filter fails loudly instead of
    /// silently shrinking what the invariant can see.
    #[test]
    fn the_declaration_covers_the_millisecond_columns_a_ts_only_filter_would_miss() {
        let ms: Vec<String> = TIMESTAMP_COLUMNS
            .iter()
            .filter(|(_, _, is_ms)| *is_ms)
            .map(|(t, c, _)| format!("{t}.{c}"))
            .collect();
        for name in [
            "_amux_interactions.created_at",
            "_amux_interactions.updated_at",
            "cmd_history.queued_at",
            "cmd_history.delivered_at",
            "cmd_history.ts",
            "dictation_history.ts",
        ] {
            assert!(
                ms.contains(&name.to_string()),
                "{name} is MILLISECONDS in the live schema and must be declared: {ms:?}"
            );
        }
        // No duplicate declarations: a column declared twice with different
        // units would make the lookup order-dependent and quietly authoritative.
        let mut names: Vec<String> = TIMESTAMP_COLUMNS
            .iter()
            .map(|(t, c, _)| format!("{t}.{c}"))
            .collect();
        let before = names.len();
        names.sort();
        names.dedup();
        assert_eq!(before, names.len(), "a column is declared twice");
    }
}

/// A schedule whose TITLE claims a cost property its `kind` contradicts (AF-216).
#[derive(Debug, Clone)]
pub struct ScheduleKindRow {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub session: String,
    /// What the schedule runs. Carried because the TITLE cannot answer the
    /// question that matters (AMUX-3680): a schedule burning a model turn on a
    /// pure shell command is just as expensive whether or not it claims to be
    /// cheap, and only the command can say which it is.
    pub command: String,
}

/// Titles that assert the schedule costs no model tokens. Kept as a list rather
/// than one string because the claim is what matters, not the spelling.
const ZERO_COST_CLAIMS: &[&str] = &["zero-token", "zero token", "no-token", "tokenless"];

/// Does this command run a program, with no prose for a model to interpret?
///
/// Deliberately conservative: it must START with something that is
/// unambiguously an invocation. Anything a person would read as an instruction
/// ("review the breaches and reply", "check X then post Y") does not match, and
/// that is the direction to be wrong in — a missed expensive schedule costs a
/// turn a day, while a false one costs a card that says "should this be shell?"
/// about a command that is prose.
///
/// `&&`/`;`/`|` chains are fine and are the common shape here
/// (`cd ~/dir && ./runner.sh x`): the first token still decides whether a shell
/// could have run the whole line.
fn is_pure_shell(command: &str) -> bool {
    let c = command.trim();
    if c.is_empty() {
        return false;
    }
    // A blank line means the author wrote a prompt with structure, not a
    // command line. Real commands here are one line, possibly chained.
    if c.contains("\n\n") {
        return false;
    }
    let first = c.split_whitespace().next().unwrap_or("");
    first.starts_with("./")
        || first.starts_with('/')
        || first.starts_with("~/")
        || first.starts_with("$(")
        || matches!(
            first,
            "cd" | "bash"
                | "sh"
                | "zsh"
                | "python"
                | "python3"
                | "node"
                | "npm"
                | "npx"
                | "curl"
                | "git"
                | "make"
                | "cargo"
                | "docker"
                | "psql"
                | "sqlite3"
                | "amux"
                | "env"
                | "export"
                | "source"
                | "echo"
                | "rsync"
                | "aws"
                | "gh"
        )
}

/// `kind: shell` runs the command directly. `kind: tmux` delivers it to a lane as
/// a PROMPT and wakes a full model turn — measured 2026-08-24 at ~$6.20 per fire
/// (2,602 schedule-caused turns against 214 declared fires/day).
///
/// So a schedule TITLED "zero-token" while running as `tmux` is not a naming
/// nitpick: it is a row asserting a cost property the row itself contradicts, and
/// it defeats exactly the audit someone would run to find this class. Both
/// specimens found on 2026-08-24 already had pure-shell commands
/// (`cd ~/Dev/... && ./tick_runner.sh opps`), so each was ONE FIELD from being
/// true, and their titles are why nobody looked.
///
/// FAILS TODAY, on purpose: 2 enabled rows. An invariant that goes green on the
/// day it ships has not been shown to discriminate — this one names its specimens
/// and can be watched to zero.
pub fn schedule_cost_titles_match_kind(rows: &[ScheduleKindRow]) -> Vec<InvariantResult> {
    const ID: &str = "schedules.cost_title_matches_kind";
    let claims_free = |t: &str| {
        let low = t.to_lowercase();
        ZERO_COST_CLAIMS.iter().any(|c| low.contains(c))
    };
    // THE TITLE IS THE WRONG OPERAND (AMUX-3680, found by gtm-ticker).
    //
    // This fired only on a CONTRADICTION — a title claiming zero-token on a row
    // that is not `shell`. So a schedule whose title says nothing about cost was
    // invisible, however expensive it was, and honesty was what evaded the
    // check. Measured 2026-08-24: this check found TWO of gtm-ticker's
    // schedules; SEVEN were spending a model turn per firing on the same
    // runner. The five it missed had made no claim, so there was nothing to
    // contradict. It reported clean on them the whole time.
    //
    // The costlier question needs no title at all: does this schedule spend a
    // model turn to run something a shell could have run? A command with no
    // prose for a model to interpret, on a kind that wakes a lane, is a wasted
    // turn per fire whatever the title says.
    //
    // Kept HIGH-PRECISION on purpose. This mints cards, and a detector that
    // guesses at "is this prose" would bury the board in judgement calls; the
    // rule below only fires on a command that unambiguously starts as a shell
    // invocation, so the false-positive it can produce is "this looks
    // self-contained, should it be shell?" — cheap to answer and usually yes.
    // A prompt like "review the SLA breaches and reply" does not match and is
    // correctly left alone.
    let liars: Vec<&ScheduleKindRow> = rows
        .iter()
        .filter(|r| r.kind != "shell" && (claims_free(&r.title) || is_pure_shell(&r.command)))
        .collect();
    if liars.is_empty() {
        return vec![InvariantResult::pass(ID)];
    }
    liars
        .iter()
        .map(|r| {
            let mut out = InvariantResult::new(ID, Status::Fail);
            // Per-schedule entity_key: two mislabelled rows are two incidents,
            // and one being corrected must not close the other's.
            out.entity_key = r.id.clone();
            out.expected = format!("schedule {} titled zero-cost runs as kind='shell'", r.id);
            out.observed = format!(
                "kind='{}' — every fire wakes a lane and costs a model turn",
                r.kind
            );
            out.evidence = serde_json::json!({
                "id": r.id,
                "title": r.title,
                "kind": r.kind,
                "session": r.session,
                "remedy": "PATCH /api/schedules/<id> {\"kind\":\"shell\"} if the command is \
                           self-contained, or retitle it — a title asserting a cost property \
                           the row contradicts is worse than no title",
            });
            out
        })
        .collect()
}

/// One (schedule_id, count) pair for [`unrecorded_schedule_outcomes_are_visible`],
/// enriched with title/session (gtm-ticker, AF-582 follow-up: a count with
/// no names sends a reader back to `/api/schedules/runs` to re-derive
/// exactly this join). `title`/`session` are empty for a schedule since
/// deleted -- the row still gets reported, just without a name to show.
pub struct UnrecordedScheduleOutcome {
    pub schedule_id: String,
    pub count: i64,
    pub title: String,
    pub session: String,
    /// Seconds the schedule's NEWEST unknown has been outstanding: to its next
    /// success, or to now when there has not been one. This is the cost of the
    /// unknown, and it is the schedule's own cadence (AMUX-4546).
    pub outstanding_s: i64,
    /// Whether any later run of this schedule has succeeded. False means the
    /// tick is still in doubt right now.
    pub recovered: bool,
    /// The schedule's own period in seconds, from `ScheduleExpr::parse` on its
    /// `schedule_expr`. `None` when the schedule is gone or its expression does
    /// not parse, and a `None` cadence is never called overdue -- an unknown
    /// deadline is not a missed one.
    pub cadence_s: Option<i64>,
    /// Whether the schedule can still fire. A disabled or deleted schedule can
    /// never record a success, so its last unknown stays outstanding forever and
    /// must not be read as a live fault (AMUX-4805).
    pub can_fire: bool,
}

/// How far past its own cadence a schedule must sit before its unrecorded tick
/// is a FAULT rather than a tick waiting for its next turn.
///
/// Measured over 7 days of live data (AMUX-4805): 38 of 39 unknowns recovered on
/// their own, and every recovery time WAS the schedule's cadence -- `every 15m`
/// came back in 14-15m, `every 30m` in 29-30m, `every 4h` in 240m, `daily` in
/// 1440m. Two of those overshot by a few seconds (30m12s on an every-30m tick),
/// so a bound at exactly 1.0 cadence would fire on the overshoot. Half a cadence
/// of grace clears that by minutes while still catching a schedule that has
/// genuinely stopped within one and a half turns.
const OVERDUE_CADENCE_NUM: i64 = 3;
const OVERDUE_CADENCE_DEN: i64 = 2;
/// The least slack any schedule gets past its owed fire (AMUX-6582). Half a
/// cadence is 30 s for an every-1m schedule, below the scheduler's own
/// dispatch jitter: on 2026-10-29 the every-1m wake-watch schedules ran with
/// gaps of 60 to 128 s, every run ok, and were reported silent 44 times in 6 h.
/// A cadence of 4 min or more already has at least this much.
const OVERDUE_MIN_SLACK_S: i64 = 120;

impl UnrecordedScheduleOutcome {
    /// Is this tick genuinely missing, as opposed to waiting for its next fire?
    ///
    /// The check this backs used to ask only "has it succeeded since", which on
    /// a box that restarts on every commit is guaranteed-true for up to one full
    /// cadence after any interrupted fire. That is why it logged 10700
    /// occurrences without self-healing: it was reporting the normal recovery
    /// window as a fault (AMUX-4805).
    pub fn is_overdue(&self) -> bool {
        if self.recovered || !self.can_fire {
            return false;
        }
        match self.cadence_s {
            Some(c) if c > 0 => {
                self.outstanding_s > c.saturating_mul(OVERDUE_CADENCE_NUM) / OVERDUE_CADENCE_DEN
            }
            // No derivable deadline, so there is nothing to be late against.
            _ => false,
        }
    }
}

/// AF-582. `delivery='unknown'` is the honest discriminator
/// fail_orphaned_cron_runs already stamps when the server restarted
/// mid-fire (AF-515) -- the fact was always recorded, and the only reader
/// was a `tracing::warn!` at startup that a fleet of agents has no reason
/// to grep for. This surfaces the same fact through the diagnostic
/// contract every lane already reads.
///
/// NAMES GO IN `observed`, NOT ONLY IN `evidence` (gtm-ticker, checking
/// live): `/api/health/invariants`' failure objects carry no `evidence` key
/// at all, and `/api/debug/invariants` returns the SAME invariant_id under
/// two DIFFERENT shapes depending on which internal list produced it --
/// one with `evidence`, one without. `observed` is the one field present on
/// every shape, so that is where a reader can actually find the breakdown
/// without knowing which shape they were handed.
///
/// Sorted by count descending: the worst offender first is the actionable
/// reading (a schedule hit 8x more than any other is a specific question
/// about ITS cadence against a restart window, not a diffuse "six things
/// were mid-fire").
///
/// A pass is genuinely zero restarts-mid-fire in the window, not merely
/// zero rows read (that distinction is the caller's `Unknown` on a failed
/// store read, not this function's problem).
///
/// # Zero was never reachable, so the check keyed on the wrong thing (AMUX-4546)
///
/// The old expectation was "0 schedule_runs with delivery='unknown' in the last
/// 24h". Measured over the seven days to 2026-09-16 it was met on none of them:
/// 26, 15, 12, 3, 4, 4, 9. The auto-builder swaps this binary on every commit,
/// 9 distinct restarts landed mid-fire in the last 24h alone, and against 716
/// fires a day a restart inside SOME schedule's delivery window is a certainty.
/// A check that cannot pass is a permanent red, which is ethos rule 3, and a
/// permanent red is where a real signal goes to hide.
///
/// # What the flat count could not say
///
/// An unknown costs whatever the schedule's own cadence is, and the headline
/// gave every one of them the same weight. The same 2026-09-16 window:
///
/// ```text
///   SCHED-320 every 15m   x4   recovered in 14.0-15.8m
///   SCHED-455 every 20m   x1   recovered in 20.3m
///   SCHED-184 every 4h    x2   recovered in 239.7m and 719.7m
///   SCHED-346 daily 8:45  x1   STILL OUT after 22.4h
///   SCHED-415 daily 18:15 x1   STILL OUT after 12.9h
/// ```
///
/// A 15-minute blip and a 22-hour gap were both "1". So the check now fails on
/// schedules whose tick is STILL outstanding, reports the recovered ones with
/// what they cost, and PASSES when every unknown in the window has been
/// followed by a success. The restarts are unchanged and still visible; what
/// changes is that the verdict tracks whether anything is actually missing.
pub fn unrecorded_schedule_outcomes_are_visible(
    window_h: i64,
    rows: &[UnrecordedScheduleOutcome],
) -> Vec<InvariantResult> {
    const ID: &str = "scheduler.unrecorded_delivery_outcomes";
    let total: i64 = rows.iter().map(|r| r.count).sum();
    let mut sorted: Vec<&UnrecordedScheduleOutcome> = rows.iter().collect();
    sorted.sort_by(|a, b| {
        b.outstanding_s
            .cmp(&a.outstanding_s)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.schedule_id.cmp(&b.schedule_id))
    });
    // THREE OUTCOMES, NOT TWO (AMUX-4805). "has not succeeded yet" splits into a
    // tick still inside its own cadence, which is the normal recovery window and
    // clears itself, and a tick that has blown past that deadline, which is the
    // only one a reader can act on. Folding them together is what made this check
    // fail 10700 times without ever self-healing.
    let (out_now, waiting): (
        Vec<&&UnrecordedScheduleOutcome>,
        Vec<&&UnrecordedScheduleOutcome>,
    ) = sorted
        .iter()
        .filter(|r| !r.recovered)
        .partition(|r| r.is_overdue());
    let recovered: Vec<&&UnrecordedScheduleOutcome> =
        sorted.iter().filter(|r| r.recovered).collect();
    let row = |r: &&&UnrecordedScheduleOutcome| {
        serde_json::json!({
            "schedule_id": r.schedule_id,
            "count": r.count,
            "title": r.title,
            "session": r.session,
            "outstanding_s": r.outstanding_s,
            "recovered": r.recovered,
            "cadence_s": r.cadence_s,
            "can_fire": r.can_fire,
        })
    };
    // BOTH LISTS IN BOTH ARMS. "no restart interrupted a fire" and "several did
    // and every schedule has since caught up" are different facts about the
    // fleet, and a bare pass reports the first while meaning the second.
    let ev = serde_json::json!({
        "total": total,
        "window_h": window_h,
        "schedules_still_out": out_now.len(),
        "schedules_recovered": recovered.len(),
        "schedules_waiting": waiting.len(),
        "still_out": out_now.iter().map(row).collect::<Vec<_>>(),
        "recovered": recovered.iter().map(row).collect::<Vec<_>>(),
        "waiting": waiting.iter().map(row).collect::<Vec<_>>(),
        "recovered_note": "these schedules fired again and succeeded, so the interrupted tick \
                           cost one cadence and nothing is outstanding. The restart is real and \
                           is not a defect in the schedule.",
        "waiting_note": "these schedules have not succeeded yet and are not late either: their \
                         next fire is still due. An interrupted tick costs one cadence, so this \
                         is the normal recovery window and it clears without anyone acting. \
                         Schedules that can never fire again (disabled or deleted) are counted \
                         here too, because a success they cannot record is not one they owe.",
    });
    if out_now.is_empty() {
        let mut ok = InvariantResult::pass(ID);
        ok.evidence = ev;
        return vec![ok];
    }
    // The cadence travels with every name. "outstanding 41m" is not actionable
    // on its own; "outstanding 41m on an every-15m tick" says it has missed most
    // of three fires and is the whole reason this row is here rather than in
    // `waiting`.
    let named: Vec<String> = out_now
        .iter()
        .map(|r| {
            let mins = r.outstanding_s / 60;
            let due = match r.cadence_s {
                Some(c) if c > 0 => format!(" on a {}m cadence", c / 60),
                _ => String::new(),
            };
            if r.title.is_empty() {
                format!(
                    "{} x{} (outstanding {}m{})",
                    r.schedule_id, r.count, mins, due
                )
            } else {
                format!(
                    "{} x{} outstanding {}m{} ({}, {})",
                    r.schedule_id, r.count, mins, due, r.title, r.session
                )
            }
        })
        .collect();
    let mut out = InvariantResult::new(ID, Status::Fail);
    out.expected = format!(
        "every delivery='unknown' run in the last {window_h}h is followed by a RECORDED outcome \
         (success, delivery or a stated refusal) within the schedule's own cadence"
    );
    out.observed = format!(
        "{} schedule(s) of the {total} unrecorded fire(s) in the last {window_h}h are PAST their \
         own next fire and have still recorded no outcome: {}. The server restarted mid-fire (AF-515); \
         status='error' on these rows is not a job failure, it is an unrecorded outcome, and for \
         these the work may simply not have happened. A further {} schedule(s) were interrupted \
         and have already caught up on their own next tick, and {} more are still inside their \
         cadence with a fire yet to come; both are in evidence and neither is a fault.",
        out_now.len(),
        named.join("; "),
        recovered.len(),
        waiting.len(),
    );
    out.evidence = ev;
    vec![out]
}

/// One enabled, recurring schedule as [`enabled_schedules_are_firing`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnabledScheduleClock {
    pub schedule_id: String,
    pub title: String,
    pub expr: String,
    /// The schedule's own period at the fire it owes: the gap from that fire
    /// to the one after it, from `ScheduleExpr::parse` and `next_run_after`,
    /// the same parser and stepper the scheduler fires on. `None` when the
    /// expression does not parse or has no future fire: an unknown deadline is
    /// never a missed one, and those rows are COUNTED in evidence rather than
    /// dropped.
    pub cadence_s: Option<i64>,
    /// Seconds from the start of the silence to the first fire the schedule
    /// then owed. Equal to the cadence for an interval; longer for a weekday
    /// schedule over a weekend or a cron that only fires in some months, which
    /// is why the deadline is measured from that fire rather than from a flat
    /// multiple of the cadence. `None` falls back to one cadence.
    pub first_due_s: Option<i64>,
    /// Seconds since the newest of: the last fire (`last_run`), creation, the
    /// last re-enable or expression change, and a passed `not_before`. A
    /// schedule re-enabled this morning has not been silent since last month.
    pub silent_s: i64,
    /// True when `last_run` is empty, so `silent_s` counts from creation (or a
    /// later re-enable) rather than from a fire.
    pub never_ran: bool,
    /// The stored `next_run`, carried for the reader: a past `next_run` says
    /// the scheduler is not picking the row up, a future one says something
    /// moved the fire out.
    pub next_run: String,
}

/// How long after server start a schedule is excused from this check, capped
/// by its own cadence. The scheduler fires every overdue row on its first tick
/// (`SCHEDULER_TICK_SECS`, 30s; missed-run policy `skip` fires the latest
/// missed occurrence), so a schedule missed during downtime is caught up within
/// a tick or two of boot. Five minutes covers a slow first tick and a deferred
/// dispatch queue without blinding a daily schedule for a whole day after each
/// of the builder's restarts, which a full-cadence grace would do.
pub const SCHEDULE_STARTUP_GRACE_S: i64 = 300;

impl EnabledScheduleClock {
    /// Silent past the first fire it owed plus half a cadence. For a regular
    /// schedule that fire is one cadence out, so this is 3/2 of the cadence:
    /// the same bound `scheduler.unrecorded_delivery_outcomes` uses
    /// (AMUX-4805 measured that healthy fires land within a few seconds of one
    /// cadence). Measuring from the owed fire keeps a weekday schedule from
    /// going red over a weekend and a seasonal cron from going red before its
    /// season starts.
    pub fn is_past_deadline(&self) -> bool {
        match self.cadence_s {
            Some(c) if c > 0 => {
                let owed = self.first_due_s.unwrap_or(c).max(0);
                let slack = (c.saturating_mul(OVERDUE_CADENCE_NUM - OVERDUE_CADENCE_DEN)
                    / OVERDUE_CADENCE_DEN)
                    .max(OVERDUE_MIN_SLACK_S);
                self.silent_s > owed.saturating_add(slack)
            }
            _ => false,
        }
    }

    /// Is the server too freshly started to hold this schedule to its deadline?
    pub fn in_startup_grace(&self, uptime_s: i64) -> bool {
        match self.cadence_s {
            Some(c) if c > 0 => uptime_s < c.min(SCHEDULE_STARTUP_GRACE_S),
            _ => false,
        }
    }

    pub fn is_silent(&self, uptime_s: i64) -> bool {
        self.is_past_deadline() && !self.in_startup_grace(uptime_s)
    }

    /// Fires missed so far, the sort key: a daily schedule two days late and an
    /// every-5m schedule two days late are not the same size of problem.
    fn missed(&self) -> i64 {
        match self.cadence_s {
            Some(c) if c > 0 => {
                let owed = self.first_due_s.unwrap_or(c).max(0);
                if self.silent_s < owed {
                    0
                } else {
                    (self.silent_s - owed) / c + 1
                }
            }
            _ => 0,
        }
    }
}

/// Rows the caller excluded before the predicate, counted so they stay visible.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScheduleFiringScope {
    /// Every enabled, non-deleted schedule, before any exclusion.
    pub total_enabled: i64,
    /// `sched_type='once'`: no cadence by design, nothing to be late against.
    pub one_shot: i64,
    /// `sched_type='event'` with no expression: fires on events only.
    pub event_only: i64,
    /// `not_before` still in the future: not due to have fired yet.
    pub not_started: i64,
    /// Seconds since this server process started.
    pub uptime_s: i64,
}

fn fmt_age(s: i64) -> String {
    if s >= 86_400 {
        format!("{}d{}h", s / 86_400, (s % 86_400) / 3600)
    } else if s >= 3600 {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}m", s / 60)
    }
}

/// `schedule.enabled_is_firing`: an ENABLED schedule claims it fires on its
/// cadence. One that has gone silent for 3/2 of that cadence has stopped.
///
/// The other schedule checks all read RUN ROWS: `target_can_receive` reads
/// refusals, `unrecorded_delivery_outcomes` reads `delivery='unknown'`,
/// `shell_owner_can_read` reads failures. Every one of them needs the
/// scheduler to have fired. If the scheduler loop stops, or a row stops being
/// picked up, there are no new rows and all three stay green. This one reads
/// the absence: `last_run` against the cadence.
///
/// The specimen that asked for it is amux-helper's stall watchdog (SCHED-812,
/// shell, `every 5m`, scripts/worker-stall-watch.sh). It watches the fleet, and
/// nothing watched it.
///
/// `last_run` is bumped for every outcome, refusals included (scheduler.rs
/// `record_run` and the cron claim path), so a schedule that fires into a
/// paused lane is not silent here; that is `target_can_receive`'s question. A
/// manual run-now also bumps it, so a manual run resets the clock by one fire.
pub fn enabled_schedules_are_firing(
    rows: &[EnabledScheduleClock],
    scope: ScheduleFiringScope,
) -> Vec<InvariantResult> {
    const ID: &str = "schedule.enabled_is_firing";
    let uptime_s = scope.uptime_s;
    let unparseable: Vec<&EnabledScheduleClock> = rows
        .iter()
        .filter(|r| !matches!(r.cadence_s, Some(c) if c > 0))
        .collect();
    let checked = rows.len() - unparseable.len();
    let grace: Vec<&EnabledScheduleClock> = rows
        .iter()
        .filter(|r| r.is_past_deadline() && r.in_startup_grace(uptime_s))
        .collect();
    let mut silent: Vec<&EnabledScheduleClock> =
        rows.iter().filter(|r| r.is_silent(uptime_s)).collect();
    silent.sort_by(|a, b| {
        b.missed()
            .cmp(&a.missed())
            .then_with(|| b.silent_s.cmp(&a.silent_s))
            .then_with(|| a.schedule_id.cmp(&b.schedule_id))
    });
    let row = |r: &&EnabledScheduleClock| {
        json!({
            "schedule_id": r.schedule_id,
            "title": r.title,
            "expr": r.expr,
            "cadence_s": r.cadence_s,
            "first_due_s": r.first_due_s,
            "silent_s": r.silent_s,
            "never_ran": r.never_ran,
            "missed_fires": r.missed(),
            "next_run": r.next_run,
        })
    };
    // Every bucket in both arms: "all of them fired on time" and "three of
    // them have expressions nobody can parse" are different facts, and a bare
    // pass would report the first while meaning the second.
    let ev = json!({
        "measured": true,
        "n_considered": rows.len(),
        "total_enabled": scope.total_enabled,
        "checked": checked,
        "unparseable": unparseable.len(),
        "unparseable_ids": unparseable
            .iter()
            .map(|r| json!({"schedule_id": r.schedule_id, "expr": r.expr}))
            .collect::<Vec<_>>(),
        "one_shot": scope.one_shot,
        "event_only": scope.event_only,
        "not_started": scope.not_started,
        "within_startup_grace": grace.len(),
        "uptime_s": uptime_s,
        "silent": silent.len(),
        "silent_schedules": silent.iter().map(row).collect::<Vec<_>>(),
        "deadline": "silent past the first fire it owed plus half its cadence (3/2 of the \
                     cadence for a regular schedule)",
        "unparseable_note": "an expression ScheduleExpr::parse rejects, or one with no future \
                             fire, has no derivable deadline, so it is never called late here. \
                             The scheduler cannot fire it on a cadence either, which is its own \
                             problem.",
        "grace_note": "past their deadline, but the server started less than \
                       min(cadence, 300s) ago. The scheduler fires missed rows on its first \
                       tick, so these are expected to clear without anyone acting.",
    });
    if silent.is_empty() {
        let mut ok = InvariantResult::pass(ID);
        ok.evidence = ev;
        return vec![ok];
    }
    let named: Vec<String> = silent
        .iter()
        .map(|r| {
            let since = if r.never_ran {
                format!("never ran, enabled {} ago", fmt_age(r.silent_s))
            } else {
                format!("last ran {} ago", fmt_age(r.silent_s))
            };
            format!(
                "{} '{}' ({}, cadence {}): {}, ~{} fire(s) missed, next_run {}",
                r.schedule_id,
                r.title,
                r.expr,
                fmt_age(r.cadence_s.unwrap_or(0)),
                since,
                r.missed(),
                if r.next_run.is_empty() {
                    "unset"
                } else {
                    &r.next_run
                },
            )
        })
        .collect();
    let mut out = InvariantResult::fail(
        ID,
        "every enabled recurring schedule has fired by its owed fire plus half a cadence \
         (3/2 of the cadence for a regular schedule)",
        format!(
            "{} of {checked} enabled schedule(s) with a parseable cadence have gone silent: {}. \
             An enabled schedule claims it fires; these have not. A next_run in the past means \
             the scheduler is not picking the row up (loop stopped, shadow mode \
             AMUX_RS_SCHEDULER=0, host guard or dispatch queue deferring); a next_run in the \
             future means something moved the fire out. Check GET /api/schedules/runs and the \
             scheduler lines in server-rs.log.",
            silent.len(),
            named.join("; "),
        ),
    );
    out.evidence = ev;
    vec![out]
}

#[cfg(test)]
mod enabled_schedule_firing_tests {
    use super::*;

    fn clock(id: &str, cadence: Option<i64>, silent: i64, never_ran: bool) -> EnabledScheduleClock {
        EnabledScheduleClock {
            schedule_id: id.into(),
            title: format!("title {id}"),
            expr: "every 5m".into(),
            cadence_s: cadence,
            first_due_s: None,
            silent_s: silent,
            never_ran,
            next_run: "2026-10-25T08:00".into(),
        }
    }
    fn scope(total: i64, uptime_s: i64) -> ScheduleFiringScope {
        ScheduleFiringScope {
            total_enabled: total,
            uptime_s,
            ..Default::default()
        }
    }
    const UP: i64 = 86_400;

    /// AMUX-6582: an every-1m schedule running with the scheduler's real gaps
    /// (60-128 s) is firing; one silent for 4 min is not.
    #[test]
    fn a_minute_schedule_is_not_silent_inside_scheduler_jitter() {
        assert!(!clock("W", Some(60), 128, false).is_past_deadline(), "a 128 s gap is jitter");
        assert!(!clock("W", Some(60), 180, false).is_past_deadline(), "the floor: owed 60 s + 120 s");
        assert!(clock("W", Some(60), 240, false).is_past_deadline(), "4 min silent on a 1 min cadence has stopped");
        assert!(clock("F", Some(300), 451, false).is_past_deadline(), "5 min cadences keep their 3/2 bound");
    }

    #[test]
    fn on_time_schedules_pass_with_counts() {
        let rows = [
            clock("S1", Some(300), 200, false),
            clock("S2", Some(86_400), 80_000, false),
        ];
        let r = enabled_schedules_are_firing(&rows, scope(2, UP));
        assert_eq!(r[0].status, Status::Pass, "{}", r[0].observed);
        assert_eq!(r[0].evidence["checked"], 2);
        assert_eq!(r[0].evidence["unparseable"], 0);
        assert_eq!(r[0].evidence["total_enabled"], 2);
    }

    #[test]
    fn a_schedule_silent_past_three_halves_of_its_cadence_fails_and_is_named() {
        // 451s on an every-5m: one second past 3/2 x 300.
        let rows = [
            clock("S1", Some(300), 451, false),
            clock("S2", Some(300), 100, false),
        ];
        let r = enabled_schedules_are_firing(&rows, scope(2, UP));
        assert_eq!(r[0].status, Status::Fail);
        assert!(r[0].observed.contains("S1 'title S1'"), "{}", r[0].observed);
        assert!(r[0].observed.contains("last ran 7m ago"), "{}", r[0].observed);
        assert!(!r[0].observed.contains("S2"), "{}", r[0].observed);
        // Exactly at the bound is not late.
        let at = [clock("S1", Some(300), 450, false)];
        assert_eq!(
            enabled_schedules_are_firing(&at, scope(1, UP))[0].status,
            Status::Pass
        );
    }

    #[test]
    fn the_deadline_runs_from_the_fire_it_owed_not_a_flat_multiple() {
        // A weekday schedule on Monday at 20:00: last ran Friday 9am (83h
        // ago), owed Monday 9am (72h after), daily cadence. 83h < 72h + 12h.
        let mut r = clock("WD", Some(86_400), 83 * 3600, false);
        r.first_due_s = Some(72 * 3600);
        assert_eq!(
            enabled_schedules_are_firing(&[r.clone()], scope(1, UP))[0].status,
            Status::Pass
        );
        // Monday 22:00: 85h, past 84h.
        r.silent_s = 85 * 3600;
        assert_eq!(
            enabled_schedules_are_firing(&[r], scope(1, UP))[0].status,
            Status::Fail
        );
    }

    #[test]
    fn worst_first_is_most_fires_missed() {
        let rows = [
            clock("DAILY", Some(86_400), 2 * 86_400, false), // 2 missed
            clock("FIVE", Some(300), 3600, false),           // 12 missed
        ];
        let obs = enabled_schedules_are_firing(&rows, scope(2, UP))[0]
            .observed
            .clone();
        assert!(obs.find("FIVE").unwrap() < obs.find("DAILY").unwrap(), "{obs}");
    }

    #[test]
    fn a_schedule_that_never_ran_fails_from_its_creation() {
        let rows = [clock("S1", Some(300), 3600, true)];
        let r = enabled_schedules_are_firing(&rows, scope(1, UP));
        assert_eq!(r[0].status, Status::Fail);
        assert!(
            r[0].observed.contains("never ran, enabled 1h0m ago"),
            "{}",
            r[0].observed
        );
    }

    #[test]
    fn an_unparseable_cadence_is_never_late_but_is_counted() {
        let rows = [
            clock("S1", None, 10 * 86_400, true),
            clock("S2", Some(300), 10, false),
        ];
        let r = enabled_schedules_are_firing(&rows, scope(2, UP));
        assert_eq!(r[0].status, Status::Pass, "{}", r[0].observed);
        assert_eq!(r[0].evidence["unparseable"], 1);
        assert_eq!(r[0].evidence["checked"], 1);
        assert_eq!(r[0].evidence["unparseable_ids"][0]["schedule_id"], "S1");
    }

    #[test]
    fn right_after_a_restart_a_late_schedule_is_in_grace_not_red() {
        let rows = [clock("S1", Some(300), 3 * 3600, false)];
        // 60s up: under min(300, 300). The scheduler has not had its catch-up tick.
        let r = enabled_schedules_are_firing(&rows, scope(1, 60));
        assert_eq!(r[0].status, Status::Pass, "{}", r[0].observed);
        assert_eq!(r[0].evidence["within_startup_grace"], 1);
        // Grace is capped at 300s even for a daily schedule.
        let daily = [clock("D", Some(86_400), 3 * 86_400, false)];
        assert_eq!(
            enabled_schedules_are_firing(&daily, scope(1, 301))[0].status,
            Status::Fail
        );
        // And an every-1m schedule only gets its own cadence.
        let minute = [clock("M", Some(60), 600, false)];
        assert_eq!(
            enabled_schedules_are_firing(&minute, scope(1, 61))[0].status,
            Status::Fail
        );
        assert_eq!(
            enabled_schedules_are_firing(&minute, scope(1, 59))[0].status,
            Status::Pass
        );
    }
}

#[cfg(test)]
mod schedule_kind_tests {
    use super::*;

    fn row(id: &str, title: &str, kind: &str) -> ScheduleKindRow {
        // Existing cells predate the command operand and are about the TITLE
        // rule, so they get prose: it does not match `is_pure_shell`, which
        // keeps each of them asserting exactly what it asserted before.
        row_cmd(id, title, kind, "review the breaches and reply")
    }

    fn row_cmd(id: &str, title: &str, kind: &str, command: &str) -> ScheduleKindRow {
        ScheduleKindRow {
            id: id.into(),
            title: title.into(),
            kind: kind.into(),
            session: "gtm-ticker".into(),
            command: command.into(),
        }
    }

    /// AMUX-3680, found by gtm-ticker after acting on this check's own output.
    ///
    /// The check found TWO of their schedules. SEVEN were spending a model turn
    /// per firing on the same runner. The five it missed made no cost claim in
    /// their titles, so there was nothing to contradict, and it reported clean
    /// on them the whole time — honesty was what evaded the check.
    ///
    /// The cell above, `an_ordinary_tmux_schedule_making_no_cost_claim_passes`,
    /// encoded that blind spot as intended behaviour. It still passes, because
    /// its command is prose; what changes is that a claimless title no longer
    /// protects a schedule whose command a shell could have run.
    #[test]
    fn a_claimless_title_no_longer_hides_a_model_turn_spent_on_a_shell_command() {
        // The real command, verbatim, from all seven of gtm-ticker's rows.
        let runner = "cd ~/Dev/mixpeek/gtm/engine && ./tick_runner.sh rb2b-inbound";

        // THE FIVE IT MISSED: no cost claim, pure shell command, kind=tmux.
        let missed = row_cmd("SCHED-200", "rb2b inbound tick", "tmux", runner);
        let out = schedule_cost_titles_match_kind(&[missed]);
        assert_eq!(out[0].status, Status::Fail, "{:?}", out[0]);
        assert_eq!(out[0].entity_key, "SCHED-200");

        // Same row on `shell` is the fixed state and must pass — otherwise the
        // check would keep firing after the remedy it prescribes.
        let fixed = row_cmd("SCHED-200", "rb2b inbound tick", "shell", runner);
        assert_eq!(
            schedule_cost_titles_match_kind(&[fixed])[0].status,
            Status::Pass
        );

        // CONTROL, and the reason the rule is conservative: a real PROMPT on a
        // model lane is not a wasted turn, and flagging it would bury the board
        // in judgement calls about what counts as prose.
        let prompt = row_cmd(
            "SCHED-999",
            "SLA sweep",
            "tmux",
            "review the SLA breaches since yesterday and reply to any over 4h",
        );
        assert_eq!(
            schedule_cost_titles_match_kind(&[prompt])[0].status,
            Status::Pass,
            "a genuine prompt must not be flagged"
        );

        // The predicate itself, both directions, since it is what decides.
        assert!(is_pure_shell(runner));
        assert!(is_pure_shell("./scripts/x.sh"));
        assert!(is_pure_shell("python3 -m foo"));
        assert!(is_pure_shell("/usr/local/bin/thing --flag"));
        assert!(!is_pure_shell("review the breaches and reply"));
        assert!(!is_pure_shell(""));
        assert!(!is_pure_shell("   "));
        // A structured prompt that HAPPENS to open with a command-looking word
        // is still a prompt: the blank line is the tell.
        assert!(!is_pure_shell(
            "curl the thing\n\nThen summarise what you saw."
        ));
    }

    /// The real specimens, verbatim from the board on 2026-08-24.
    #[test]
    fn a_zero_token_title_running_as_tmux_is_named() {
        let rows = vec![
            row(
                "SCHED-1",
                "Opps tick: booked meetings -> Lightfield (zero-token, GT-62)",
                "tmux",
            ),
            row(
                "SCHED-2",
                "rb2b inbound tick: sink -> Lightfield, zero-token (playbook 05)",
                "tmux",
            ),
        ];
        let out = schedule_cost_titles_match_kind(&rows);
        assert_eq!(
            out.len(),
            2,
            "two mislabelled rows are TWO incidents, not one"
        );
        assert!(out.iter().all(|r| r.status == Status::Fail));
        // entity_key must be per-schedule, or correcting one closes the other's incident.
        let keys: Vec<&str> = out.iter().map(|r| r.entity_key.as_str()).collect();
        assert_eq!(keys, vec!["SCHED-1", "SCHED-2"]);
        assert!(out[0].observed.contains("tmux"));
    }

    /// NEGATIVE CONTROL 1: the claim is TRUE. A check that failed here would be
    /// telling every correctly-configured schedule it is wrong.
    #[test]
    fn a_zero_token_title_running_as_shell_passes() {
        let rows = vec![row("SCHED-3", "Opps tick (zero-token, GT-62)", "shell")];
        let out = schedule_cost_titles_match_kind(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, Status::Pass);
    }

    /// NEGATIVE CONTROL 2: `tmux` is the CORRECT kind for most schedules — the
    /// defect is the contradiction, not the kind. Without this cell, a check that
    /// simply flagged every `tmux` row would pass the first cell perfectly and
    /// fail 50 innocent schedules in production.
    #[test]
    fn an_ordinary_tmux_schedule_making_no_cost_claim_passes() {
        let rows = vec![
            row(
                "SCHED-4",
                "MVS reliability/uptime — closed-loop health",
                "tmux",
            ),
            row("SCHED-5", "TS P0-P2 driver", "tmux"),
        ];
        let out = schedule_cost_titles_match_kind(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].status,
            Status::Pass,
            "a tmux schedule that claims nothing is fine"
        );
    }

    /// The claim is matched on MEANING, not one spelling, and case-insensitively.
    #[test]
    fn the_claim_is_matched_in_its_other_spellings() {
        for t in [
            "Nightly sweep (Zero-Token)",
            "tokenless tick",
            "no-token relay",
        ] {
            let out = schedule_cost_titles_match_kind(&[row("S", t, "tmux")]);
            assert_eq!(
                out[0].status,
                Status::Fail,
                "{t} asserts zero cost and runs as tmux"
            );
        }
    }
}

#[cfg(test)]
mod unrecorded_schedule_outcome_tests {
    use super::*;

    /// Still-outstanding by default, so every test written before AMUX-4546
    /// keeps exercising the FAIL arm it was written against. Those tests are
    /// about how a failure READS, and that is unchanged.
    /// Still-outstanding AND past its deadline by default (outstanding 3600s on
    /// a 600s cadence), so every test written before AMUX-4805 keeps exercising
    /// the FAIL arm it was written against.
    fn row(id: &str, count: i64, title: &str, session: &str) -> UnrecordedScheduleOutcome {
        UnrecordedScheduleOutcome {
            schedule_id: id.into(),
            count,
            title: title.into(),
            session: session.into(),
            outstanding_s: 3600,
            recovered: false,
            cadence_s: Some(600),
            can_fire: true,
        }
    }

    /// A schedule that was interrupted and has since succeeded.
    fn recovered_row(id: &str, count: i64, outstanding_s: i64) -> UnrecordedScheduleOutcome {
        UnrecordedScheduleOutcome {
            schedule_id: id.into(),
            count,
            title: String::new(),
            session: String::new(),
            outstanding_s,
            recovered: true,
            cadence_s: Some(600),
            can_fire: true,
        }
    }

    /// Interrupted, not yet succeeded, and NOT late: its next fire is still due.
    fn waiting_row(id: &str, outstanding_s: i64, cadence_s: i64) -> UnrecordedScheduleOutcome {
        UnrecordedScheduleOutcome {
            schedule_id: id.into(),
            count: 1,
            title: String::new(),
            session: String::new(),
            outstanding_s,
            recovered: false,
            cadence_s: Some(cadence_s),
            can_fire: true,
        }
    }

    #[test]
    fn zero_rows_in_the_window_passes() {
        let out = unrecorded_schedule_outcomes_are_visible(24, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, Status::Pass);
    }

    /// AF-582's own measured incident shape: 21 rows, 15 distinct schedules.
    /// The fix is visibility, so the failure must carry both the total and
    /// the per-schedule breakdown -- a reader deciding "is this the same
    /// incident as an hour ago" needs the schedule IDs, not just a count.
    #[test]
    fn a_restart_burst_fails_and_names_every_affected_schedule() {
        let rows = vec![
            row("SCHED-1", 3, "Nightly sweep", "gtm-ticker"),
            row("SCHED-2", 1, "", ""),
        ];
        let out = unrecorded_schedule_outcomes_are_visible(24, &rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, Status::Fail);
        assert!(
            out[0].observed.contains("2 schedule"),
            "{}",
            out[0].observed
        );
        // AMUX-4546 moved the breakdown from `by_schedule` to the still_out /
        // recovered split. The PROPERTY this test exists for is unchanged:
        // every affected schedule is named, not just counted.
        let still_out = out[0].evidence["still_out"]
            .as_array()
            .expect("evidence carries the breakdown");
        assert_eq!(
            still_out.len(),
            2,
            "every affected schedule must be named, not just the total"
        );
        assert_eq!(out[0].evidence["total"], 4);
        assert!(
            out[0].observed.contains("SCHED-1") && out[0].observed.contains("SCHED-2"),
            "{}",
            out[0].observed
        );
    }

    /// AF-582 follow-up, gtm-ticker: `/api/health/invariants` carries no
    /// `evidence` key at all on its failure objects, and `/api/debug/invariants`
    /// returns the SAME invariant_id under two different shapes -- one WITH
    /// evidence, one without. `observed` is the only field present on every
    /// shape, so the names have to live there, not only in evidence.
    #[test]
    fn the_names_are_in_observed_not_only_in_evidence() {
        let rows = vec![
            row(
                "SCHED-439",
                8,
                "Focus-trim accountability tick",
                "mixpeek-orchestrator",
            ),
            row("SCHED-320", 2, "MVS breaker decay tick", "mvs-infra"),
            row("SCHED-184", 1, "Hand-Raiser SLA Monitor", "gtm-ticker"),
        ];
        let out = unrecorded_schedule_outcomes_are_visible(24, &rows);
        for needle in [
            "SCHED-439",
            "Focus-trim accountability tick",
            "mixpeek-orchestrator",
            "SCHED-320",
            "SCHED-184",
        ] {
            assert!(
                out[0].observed.contains(needle),
                "observed must name {needle}: {}",
                out[0].observed
            );
        }
    }

    /// The worst offender first, so the reading is "one schedule is hit 8x
    /// more than anything else" rather than a diffuse "six things fired
    /// late" -- the ordering IS the actionable claim, not cosmetics.
    ///
    /// AMUX-4546: the primary key is now how long the tick has been
    /// OUTSTANDING, with count as the tiebreak. All three rows here carry the
    /// same outstanding time, so this still pins the count ordering it was
    /// written for.
    #[test]
    fn schedules_are_ordered_worst_offender_first() {
        let rows = vec![
            row("SCHED-A", 1, "", ""),
            row("SCHED-B", 8, "", ""),
            row("SCHED-C", 2, "", ""),
        ];
        let out = unrecorded_schedule_outcomes_are_visible(24, &rows);
        let pos_b = out[0].observed.find("SCHED-B").expect("B present");
        let pos_c = out[0].observed.find("SCHED-C").expect("C present");
        let pos_a = out[0].observed.find("SCHED-A").expect("A present");
        assert!(
            pos_b < pos_c && pos_c < pos_a,
            "expected B (8) < C (2) < A (1): {}",
            out[0].observed
        );
    }

    /// THE LONGEST-OUTSTANDING TICK LEADS, NOT THE MOST FREQUENT (AMUX-4546).
    ///
    /// Measured on the live board 2026-09-16: SCHED-320 fires every 15m and
    /// took 4 of the 9 unknowns, every one recovered on its own next tick.
    /// SCHED-346 fires daily, took 1, and was still outstanding 22.4 hours
    /// later. Ordering by count puts the harmless one first and the reader
    /// spends their attention on a 15-minute blip.
    ///
    /// AMUX-4805 RESCORED THE SCENARIO, NOT THE PROPERTY. 22.4 hours on a DAILY
    /// schedule is inside its own cadence, so that row is now `waiting` and the
    /// result would be a pass. The daily tick here has therefore missed its fire
    /// outright (40h, well past the one-and-a-half-cadence bound), which is the
    /// same reader-facing situation the cell was written about and is still a
    /// fault. What this test pins is unchanged: the long-outstanding tick leads.
    #[test]
    fn a_long_outstanding_tick_outranks_a_frequent_but_recovered_one() {
        let rows = vec![
            recovered_row("SCHED-320", 4, 15 * 60),
            UnrecordedScheduleOutcome {
                schedule_id: "SCHED-346".into(),
                count: 1,
                title: "rb2b inbound tick".into(),
                session: "gtm-ticker".into(),
                outstanding_s: 40 * 3600,
                recovered: false,
                cadence_s: Some(86_400),
                can_fire: true,
            },
        ];
        let out = unrecorded_schedule_outcomes_are_visible(24, &rows);
        assert_eq!(out[0].status, Status::Fail);
        assert!(
            out[0].observed.contains("SCHED-346"),
            "the outstanding one leads: {}",
            out[0].observed
        );
        assert!(
            !out[0].observed.contains("SCHED-320 x4"),
            "the recovered 4x must not be in the headline: {}",
            out[0].observed
        );
        assert!(
            out[0].observed.contains("2400m"),
            "the cost is stated in the headline: {}",
            out[0].observed
        );
        assert_eq!(out[0].evidence["schedules_still_out"], serde_json::json!(1));
        assert_eq!(out[0].evidence["schedules_recovered"], serde_json::json!(1));
        // SHOWN, NOT DROPPED. The recovered schedule stays in the payload: a
        // reader has to be able to see the restart happened and see that it
        // cost one cadence.
        assert_eq!(
            out[0].evidence["recovered"][0]["schedule_id"],
            serde_json::json!("SCHED-320")
        );
    }

    /// THE SORT IS TESTED HERE, NOT BY THE CELL ABOVE (AMUX-4546).
    ///
    /// Found by mutation, and worth stating because the cell above LOOKS like
    /// it pins the ordering. It does not: its two rows are in different
    /// partitions, so only one ever reaches the headline and the comparator
    /// never has to discriminate. Swapping the sort to count-first left it
    /// green. That is coverage of partition-or-ordering reported as coverage
    /// of ordering.
    ///
    /// Both rows here are STILL OUT, so the partition cannot decide it, and
    /// their two keys disagree: count puts the 4x first, outstanding time puts
    /// the much older one first. That is the live shape on 2026-09-16, where
    /// ordering by count would have led with four recovered 15-minute blips.
    ///
    /// AMUX-4805: both rows now carry a cadence they are genuinely PAST, which
    /// is what keeps them in the same partition. Under the corrected bound the
    /// old numbers (15m outstanding on an every-15m tick, 22h on a daily) are
    /// both inside their own cadence, so neither would have reached the
    /// headline and this cell would have stopped discriminating anything.
    #[test]
    fn among_outstanding_schedules_the_costliest_leads_not_the_most_frequent() {
        let mut frequent = row("SCHED-FREQ", 4, "every 15m tick", "mvs-infra");
        frequent.cadence_s = Some(15 * 60);
        frequent.outstanding_s = 40 * 60;
        let mut costly = row("SCHED-DAILY", 1, "daily tick", "gtm-ticker");
        costly.cadence_s = Some(86_400);
        costly.outstanding_s = 42 * 3600;
        let out = unrecorded_schedule_outcomes_are_visible(24, &[frequent, costly]);
        assert_eq!(out[0].status, Status::Fail);
        let pos_costly = out[0].observed.find("SCHED-DAILY").expect("daily present");
        let pos_frequent = out[0]
            .observed
            .find("SCHED-FREQ")
            .expect("frequent present");
        assert!(
            pos_costly < pos_frequent,
            "22h outstanding must outrank 4 blips of 15m; ordering by COUNT is the defect this \
             check was changed to fix: {}",
            out[0].observed
        );
    }

    /// EVERY UNKNOWN RECOVERED IS A PASS, AND IT SAYS WHY (AMUX-4546).
    ///
    /// The old expectation was zero unknowns in 24h. Over the seven days to
    /// 2026-09-16 that was met on none of them (26, 15, 12, 3, 4, 4, 9),
    /// because the auto-builder restarts this binary on every commit and 716
    /// fires a day guarantee one lands mid-delivery. A check that cannot pass
    /// is a permanent red, and a permanent red is where a real signal hides.
    ///
    /// "no restart interrupted a fire" and "several did and every schedule has
    /// caught up" are different facts, so the pass has to carry the second.
    #[test]
    fn a_window_where_every_interrupted_schedule_caught_up_passes_with_the_history_visible() {
        let rows = vec![
            recovered_row("SCHED-320", 4, 15 * 60),
            recovered_row("SCHED-455", 1, 20 * 60),
        ];
        let out = unrecorded_schedule_outcomes_are_visible(24, &rows);
        assert_eq!(
            out[0].status,
            Status::Pass,
            "nothing is outstanding: {:?}",
            out[0]
        );
        let ev = &out[0].evidence;
        assert_eq!(
            ev["total"],
            serde_json::json!(5),
            "the restarts are still counted: {ev}"
        );
        assert_eq!(ev["schedules_still_out"], serde_json::json!(0), "{ev}");
        assert_eq!(ev["schedules_recovered"], serde_json::json!(2), "{ev}");
        assert!(
            ev["recovered_note"]
                .as_str()
                .unwrap_or_default()
                .contains("cost one cadence"),
            "a pass with 5 interrupted fires behind it must explain itself: {ev}"
        );
    }

    /// A schedule deleted after firing still gets reported -- an empty
    /// title/session must not make the row disappear or crash the format.
    #[test]
    fn a_deleted_schedule_still_reports_by_id() {
        let out = unrecorded_schedule_outcomes_are_visible(24, &[row("SCHED-GONE", 1, "", "")]);
        assert!(
            out[0].observed.contains("SCHED-GONE"),
            "{}",
            out[0].observed
        );
    }

    /// The window is part of the CLAIM, not decoration: a reader comparing
    /// this to a different invocation must be able to tell whether they are
    /// looking at the same population.
    #[test]
    fn the_window_hours_appear_in_both_the_claim_and_the_evidence() {
        let out = unrecorded_schedule_outcomes_are_visible(6, &[row("SCHED-1", 1, "", "")]);
        assert!(out[0].expected.contains("6h"), "{}", out[0].expected);
        assert!(out[0].observed.contains("6h"), "{}", out[0].observed);
        assert_eq!(out[0].evidence["window_h"], 6);
    }

    /// AMUX-4805, the defect this check was filed 10700 times for.
    ///
    /// An interrupted tick cannot succeed until the schedule fires again, so
    /// "has not succeeded since" is GUARANTEED TRUE for up to one full cadence
    /// after every restart. On a box whose auto-builder restarts the server on
    /// every commit that condition is permanent, which is why it never
    /// self-healed. Measured over 7 days: 38 of 39 unknowns recovered on their
    /// own and every recovery time was the schedule's own cadence.
    #[test]
    fn a_tick_inside_its_own_cadence_is_waiting_not_failing() {
        // 10 minutes into a 4-hour cadence: the live SCHED-173 shape.
        let out =
            unrecorded_schedule_outcomes_are_visible(24, &[waiting_row("SCHED-173", 600, 14_400)]);
        assert_eq!(out[0].status, Status::Pass, "observed: {}", out[0].observed);
        assert_eq!(out[0].evidence["schedules_waiting"], 1);
        assert_eq!(out[0].evidence["schedules_still_out"], 0);
    }

    /// The other side of the same bound, or the check would pass on everything.
    #[test]
    fn a_tick_past_its_own_cadence_still_fails_and_says_the_cadence() {
        // 41 minutes outstanding on an every-15m tick: nearly three missed fires.
        let out =
            unrecorded_schedule_outcomes_are_visible(24, &[waiting_row("SCHED-320", 2_460, 900)]);
        assert_eq!(out[0].status, Status::Fail, "evidence: {}", out[0].evidence);
        assert!(
            out[0].observed.contains("15m cadence"),
            "the cadence is the reason it is late: {}",
            out[0].observed
        );
    }

    /// A disabled schedule can never record a success, so its last unknown stays
    /// outstanding for as long as the row survives. Reading that as a live fault
    /// is a false positive nobody can ever clear: the honest move is to stop
    /// asking a schedule that cannot fire to prove that it did.
    #[test]
    fn a_schedule_that_can_never_fire_again_is_not_an_outstanding_fault() {
        let mut r = waiting_row("SCHED-455", 4_308 * 60, 7_200);
        r.can_fire = false;
        let out = unrecorded_schedule_outcomes_are_visible(24, &[r]);
        assert_eq!(out[0].status, Status::Pass, "observed: {}", out[0].observed);
        assert_eq!(out[0].evidence["schedules_waiting"], 1);
    }

    /// An underivable cadence is not a missed deadline. A schedule whose
    /// expression does not parse has no next fire to be late against, and
    /// guessing one would reintroduce exactly the false positive above.
    #[test]
    fn an_unknown_cadence_is_never_called_overdue() {
        let mut r = waiting_row("SCHED-X", 99_999, 900);
        r.cadence_s = None;
        let out = unrecorded_schedule_outcomes_are_visible(24, &[r]);
        assert_eq!(out[0].status, Status::Pass, "observed: {}", out[0].observed);
    }

    /// The three buckets are independent, and a real fault must still surface
    /// when it is sitting beside healthy rows. This is the shape the live fleet
    /// produces: a burst of restarts, most already caught up, some mid-cadence,
    /// one genuinely stuck.
    #[test]
    fn one_genuine_fault_is_not_hidden_by_the_healthy_rows_beside_it() {
        let rows = vec![
            recovered_row("SCHED-A", 2, 900),
            waiting_row("SCHED-B", 600, 14_400),
            waiting_row("SCHED-C", 2_460, 900),
        ];
        let out = unrecorded_schedule_outcomes_are_visible(24, &rows);
        assert_eq!(out[0].status, Status::Fail);
        assert_eq!(out[0].evidence["schedules_recovered"], 1);
        assert_eq!(out[0].evidence["schedules_waiting"], 1);
        assert_eq!(out[0].evidence["schedules_still_out"], 1);
        assert!(out[0].observed.contains("SCHED-C"), "{}", out[0].observed);
        assert!(
            !out[0].observed.contains("SCHED-B"),
            "a waiting tick must not be named as a fault: {}",
            out[0].observed
        );
    }
}

// ---------------------------------------------------------------------------
// N. Nonterminal cards record what moves them, per status (AMUX-4540).
// ---------------------------------------------------------------------------

pub struct DispositionRow {
    pub id: String,
    pub status: String,
    pub next_action: Option<String>,
    pub session: Option<String>,
    pub item_type: String,
    /// The typed ask: `ask_question`, else `decision_question` (AF-318).
    pub ask: Option<String>,
    pub reviewer: Option<String>,
    /// What it waits on, in words: `blocked_on`, else `waiting_on`.
    pub waiting_on: Option<String>,
    /// A recorded `depends_on` edge.
    pub has_dependency: bool,
    /// The lane an armed card calls back, which is what fires it.
    pub callback_session: Option<String>,
}

fn present(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|s| !s.trim().is_empty())
}

/// What a card in `status` must record so a stranger can tell what moves it,
/// or `None` when the status needs nothing beyond itself.
///
/// AMUX-4540. Each arm names the field that status's OWN mechanism reads.
/// This check used to demand `next_action` of every nonterminal card, but
/// `next_action` is the continuation contract, written on the transition into
/// `doing` (`doing_requires_next_action`). A needsyou card's next move is its
/// typed ask, which the needsyou gate requires (AF-318); a review card waits
/// on its reviewer; blocked and armed cards wait on something they must name.
/// Measured on the live board 2026-09-14: 381 of 479 cards "failed" the old
/// rule, and 207 of the 226 needsyou among them carried a typed ask. The
/// autofix card that first filed it read 538 of 538, so the check never had a
/// passing baseline to regress from. `todo` is the dispatch queue; whether it
/// can be offered is board.todo_is_reachable_by_dispatch.
pub fn disposition_needs(status: &str) -> Option<&'static str> {
    match status {
        "done" | "verified" | "discarded" | "backlog" | "todo" => None,
        "doing" => Some("next_action"),
        "needsyou" => Some("a typed ask (ask_question) or next_action"),
        "review" => Some("a reviewer or next_action"),
        "armed" => {
            Some("what fires it (blocked_on, waiting_on, depends_on or a callback) or next_action")
        }
        // Blocked, and any status outside the vocabulary, which to_task reads as Blocked.
        _ => Some("what it waits on (blocked_on, waiting_on or depends_on) or next_action"),
    }
}

fn records_disposition(c: &DispositionRow) -> bool {
    let next = present(&c.next_action);
    match c.status.as_str() {
        "doing" => next,
        "needsyou" => next || present(&c.ask),
        "review" => next || present(&c.reviewer),
        "armed" => {
            next || present(&c.waiting_on) || c.has_dependency || present(&c.callback_session)
        }
        _ => next || present(&c.waiting_on) || c.has_dependency,
    }
}

pub fn nonterminal_has_disposition(cards: &[DispositionRow]) -> Vec<InvariantResult> {
    const ID: &str = "board.nonterminal_has_disposition";
    if cards.is_empty() {
        return vec![InvariantResult::unknown(ID, "no cards to check")];
    }
    let checked: Vec<&DispositionRow> = cards
        .iter()
        .filter(|c| disposition_needs(&c.status).is_some())
        .collect();
    if checked.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(serde_json::json!({
            "checked": 0,
            "n_considered": cards.len(),
            "reason": "no card is in a status that must record a disposition",
        }))];
    }
    let mut by_status: std::collections::BTreeMap<&str, (usize, usize)> =
        std::collections::BTreeMap::new();
    let mut missing: Vec<&DispositionRow> = Vec::new();
    for c in &checked {
        let entry = by_status.entry(c.status.as_str()).or_default();
        entry.0 += 1;
        if !records_disposition(c) {
            entry.1 += 1;
            missing.push(c);
        }
    }
    let by_status_json: serde_json::Map<String, serde_json::Value> = by_status
        .iter()
        .map(|(s, (n, m))| {
            (
                s.to_string(),
                serde_json::json!({"checked": n, "missing": m, "needs": disposition_needs(s)}),
            )
        })
        .collect();
    if missing.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(serde_json::json!({
            "checked": checked.len(),
            "n_considered": cards.len(),
            "by_status": by_status_json,
        }))];
    }
    let summary = by_status
        .iter()
        .filter(|(_, (_, m))| *m > 0)
        .map(|(s, (_, m))| format!("{s} {m}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sample: Vec<_> = missing
        .iter()
        .take(10)
        .map(|c| serde_json::json!({"id": c.id, "status": c.status, "session": c.session, "needs": disposition_needs(&c.status)}))
        .collect();
    vec![InvariantResult::fail(
        ID,
        "every nonterminal card records what moves it: doing a next_action, needsyou a typed ask, review a reviewer, blocked and armed what they wait on (todo is the dispatch queue)".to_string(),
        format!("{} of {} cards record no disposition for their status ({summary})", missing.len(), checked.len()),
    )
    .evidence(serde_json::json!({
        "missing_count": missing.len(),
        "nonterminal_count": checked.len(),
        "n_considered": cards.len(),
        "by_status": by_status_json,
        "sample": sample,
    }))]
}

#[cfg(test)]
mod disposition_tests {
    use super::*;

    fn row(id: &str, status: &str, next_action: Option<&str>) -> DispositionRow {
        DispositionRow {
            id: id.into(),
            status: status.into(),
            next_action: next_action.map(Into::into),
            session: Some("test".into()),
            item_type: "code".into(),
            ask: None,
            reviewer: None,
            waiting_on: None,
            has_dependency: false,
            callback_session: None,
        }
    }

    #[test]
    fn all_nonterminal_with_disposition_passes() {
        let cards = vec![
            row("A-1", "doing", Some("implement the thing")),
            row("A-2", "todo", Some("pick this up")),
        ];
        assert_eq!(nonterminal_has_disposition(&cards)[0].status, Status::Pass);
    }

    #[test]
    fn terminal_cards_without_disposition_still_pass() {
        let cards = vec![
            row("A-1", "done", None),
            row("A-2", "verified", None),
            row("A-3", "discarded", None),
        ];
        assert_eq!(nonterminal_has_disposition(&cards)[0].status, Status::Pass);
    }

    #[test]
    fn nonterminal_without_disposition_fails() {
        let cards = vec![
            row("A-1", "doing", None),
            row("A-2", "todo", Some("pick up")),
        ];
        let out = nonterminal_has_disposition(&cards);
        assert_eq!(out[0].status, Status::Fail);
    }

    #[test]
    fn empty_next_action_counts_as_missing() {
        let cards = vec![row("A-1", "doing", Some("  "))];
        assert_eq!(nonterminal_has_disposition(&cards)[0].status, Status::Fail);
    }

    /// AMUX-4540. Each status passes on the field its own gate reads, and a
    /// queued todo needs nothing beyond being queued.
    #[test]
    fn each_status_is_judged_by_the_field_its_own_mechanism_reads() {
        let mut ask = row("N-1", "needsyou", None);
        ask.ask = Some("Approve the spend?".into());
        let mut rev = row("R-1", "review", None);
        rev.reviewer = Some("amux-testing".into());
        let mut dep = row("B-1", "blocked", None);
        dep.has_dependency = true;
        let mut wait = row("B-2", "blocked", None);
        wait.waiting_on = Some("The owner's answer to MG-1369".into());
        let mut fires = row("W-1", "armed", None);
        fires.callback_session = Some("ts-gke".into());
        let queued = row("T-1", "todo", None);
        let out = nonterminal_has_disposition(&[ask, rev, dep, wait, fires, queued]);
        assert_eq!(out[0].status, Status::Pass, "{:?}", out[0]);
        assert_eq!(
            out[0].evidence["checked"], 5,
            "todo is not checked: {}",
            out[0].evidence
        );
    }

    /// A field that belongs to another status does not stand in: a reviewer
    /// tells a stranger nothing about what to do next on a card being worked,
    /// and a needsyou card that only names what it waits on still asks nothing.
    #[test]
    fn a_field_that_belongs_to_another_status_does_not_count() {
        let mut doing = row("D-1", "doing", None);
        doing.reviewer = Some("amux-testing".into());
        let mut asks_nothing = row("N-2", "needsyou", None);
        asks_nothing.waiting_on = Some("Owner".into());
        let bare_review = row("R-2", "review", None);
        let bare_armed = row("W-2", "armed", None);
        let out = nonterminal_has_disposition(&[doing, asks_nothing, bare_review, bare_armed]);
        assert_eq!(out[0].status, Status::Fail);
        let ev = &out[0].evidence;
        assert_eq!(ev["missing_count"], 4, "{ev}");
        assert_eq!(ev["by_status"]["doing"]["missing"], 1, "{ev}");
        assert_eq!(
            ev["by_status"]["needsyou"]["needs"], "a typed ask (ask_question) or next_action",
            "{ev}"
        );
        assert!(
            out[0].observed.contains("4 of 4 cards"),
            "{}",
            out[0].observed
        );
        assert!(
            out[0]
                .observed
                .contains("armed 1, doing 1, needsyou 1, review 1"),
            "{}",
            out[0].observed
        );
    }
}

#[cfg(test)]
mod todo_reachable_tests {
    use super::*;

    /// AF-535. Both arms, because a check that only ever sees zero is not a
    /// check: with nothing stranded it must PASS, and with a stranded lane it
    /// must FAIL and NAME the lane, since the remedy is a human decision about
    /// whose queue those cards belong in.
    #[test]
    fn a_lane_the_dispatcher_skips_is_named_not_just_counted() {
        let clean = todo_is_reachable_by_dispatch(&[], 209);
        assert_eq!(clean[0].status, Status::Pass);

        let bad = todo_is_reachable_by_dispatch(&[("amux".to_string(), 123)], 209);
        assert_eq!(bad[0].status, Status::Fail);
        let d = format!("{:?}", bad[0]);
        assert!(
            d.contains("amux (123)"),
            "must name the lane and its count: {d}"
        );
        assert!(
            d.contains("123 of 209"),
            "must give the denominator, not a bare count: {d}"
        );
        // 123*100/209 = 58.85, and integer division TRUNCATES to 58. Asserted on
        // the truncated value deliberately: truncation understates the problem,
        // which is the safe direction for a number that argues for attention.
        assert!(
            d.contains("(58%)"),
            "a percentage is what makes the count legible: {d}"
        );
    }

    /// The refusal must not push the reader toward the destructive remedy. This
    /// is AF-137's lesson quoted forward: a bulk reassign is exactly the wrong
    /// move and the message has to say so, because it is the obvious one.
    #[test]
    fn the_message_offers_backlog_and_refuses_a_bulk_assign() {
        let bad = todo_is_reachable_by_dispatch(&[("amux".to_string(), 123)], 209);
        let d = format!("{:?}", bad[0]);
        assert!(
            d.contains("backlog"),
            "must offer the non-destructive exit: {d}"
        );
        assert!(
            d.contains("Do NOT bulk-assign"),
            "must refuse the destructive one: {d}"
        );
    }

    /// A zero must be distinguishable from an unmeasured run: the PASS arm
    /// carries the population it looked at, or "0 stranded" cannot be told
    /// apart from "no cards examined" (ethos rule 4).
    #[test]
    fn a_clean_pass_still_publishes_what_it_counted() {
        let clean = todo_is_reachable_by_dispatch(&[], 209);
        let d = format!("{:?}", clean[0]);
        assert!(
            d.contains("209"),
            "a pass must say how big the population was: {d}"
        );
    }
}

#[cfg(test)]
mod schedule_target_tests {
    use super::*;

    fn sched(
        id: &str,
        target: &str,
        cause: &str,
        refusals: i64,
        terminal: bool,
    ) -> UndeliverableSchedule {
        UndeliverableSchedule {
            schedule_id: id.into(),
            title: format!("{id} tick"),
            target: target.into(),
            cause: cause.into(),
            refusals,
            terminal,
        }
    }

    /// Nothing refusing is a pass, and the pass still publishes the population
    /// it looked at. A bare pass cannot be told from a probe that found no
    /// schedules at all.
    #[test]
    fn no_undeliverable_schedules_passes_and_says_what_it_counted() {
        let out = schedule_targets_can_receive(&[], 71);
        assert_eq!(out[0].status, Status::Pass);
        assert_eq!(out[0].evidence["undeliverable"], 0);
        assert_eq!(out[0].evidence["total_enabled"], 71);
    }

    /// The live shape this was built from: SCHED-424 firing into an ARCHIVED
    /// amux-cloud 479 times, beside schedules whose targets are merely paused.
    /// Both are reported, and they are reported SEPARATELY, because disabling a
    /// schedule whose lane resumes tomorrow is the wrong move.
    #[test]
    fn terminal_and_temporary_targets_are_counted_and_named_apart() {
        let rows = vec![
            sched("SCHED-424", "amux-cloud", "archived", 479, true),
            sched("SCHED-402", "mixpeek-frustrations", "paused", 471, false),
            sched("SCHED-419", "ts-gke", "paused", 195, false),
        ];
        let out = schedule_targets_can_receive(&rows, 71);
        assert_eq!(out[0].status, Status::Fail);
        assert_eq!(out[0].evidence["terminal_count"], 1);
        assert_eq!(out[0].evidence["temporary_count"], 2);
        assert_eq!(out[0].evidence["undeliverable"], 3);
        // The archived one is the actionable subset and must be named as such.
        assert_eq!(out[0].evidence["terminal"][0]["schedule_id"], "SCHED-424");
        for needle in ["SCHED-424", "amux-cloud", "archived", "SCHED-402", "ts-gke"] {
            assert!(
                out[0].observed.contains(needle),
                "observed must name {needle}: {}",
                out[0].observed
            );
        }
    }

    /// A paused-only window must NOT read as "nothing can ever receive these".
    /// The counts are the discriminator a reader acts on, so they have to be
    /// right when one bucket is empty.
    #[test]
    fn only_temporary_targets_reports_zero_terminal_rather_than_folding_them_in() {
        let rows = vec![sched(
            "SCHED-402",
            "mixpeek-frustrations",
            "paused",
            471,
            false,
        )];
        let out = schedule_targets_can_receive(&rows, 71);
        assert_eq!(out[0].status, Status::Fail);
        assert_eq!(out[0].evidence["terminal_count"], 0);
        assert_eq!(out[0].evidence["temporary_count"], 1);
        assert!(
            out[0]
                .observed
                .contains("0 have a target that can NEVER receive"),
            "a temporary-only window must say zero terminal: {}",
            out[0].observed
        );
    }

    /// Worst first, and worst means the terminal ones: a target that can never
    /// receive outranks a longer-running paused one, because only the first is
    /// a decision someone can make today.
    #[test]
    fn a_terminal_target_leads_even_when_a_temporary_one_has_more_refusals() {
        let rows = vec![
            sched("SCHED-PAUSED", "ts-gke", "paused", 9999, false),
            sched("SCHED-ARCH", "amux-cloud", "archived", 12, true),
        ];
        let out = schedule_targets_can_receive(&rows, 71);
        let pos_arch = out[0]
            .observed
            .find("SCHED-ARCH")
            .expect("archived present");
        let pos_paused = out[0]
            .observed
            .find("SCHED-PAUSED")
            .expect("paused present");
        assert!(
            pos_arch < pos_paused,
            "the archived target leads; refusal count is the tiebreak, not the key: {}",
            out[0].observed
        );
    }
}

#[cfg(test)]
mod repeat_offer_tests {
    use super::*;

    fn pair(l: &str, c: &str, n: i64) -> RepeatOfferPair {
        RepeatOfferPair {
            lane: l.into(),
            card: c.into(),
            claims: n,
            card_closed: false,
        }
    }

    fn closed_pair(l: &str, c: &str, n: i64) -> RepeatOfferPair {
        RepeatOfferPair {
            lane: l.into(),
            card: c.into(),
            claims: n,
            card_closed: true,
        }
    }

    /// A RESOLVED BURST MUST NOT READ AS A LIVE ONE (AMUX-4541).
    ///
    /// Measured on the live board 2026-09-16: 40 pairs over threshold carrying
    /// 847 claims, of which 23 pairs and 742 claims are on cards that have SINCE
    /// CLOSED. The headline said "worst 315x", and that pair is
    /// desktop/DESKT-30, a verified card whose last claim landed 55 minutes
    /// before its final update. The worst pair anyone can still act on is 25x.
    /// The counts were right and the framing aimed the reader at the 88% of the
    /// claims that nothing can be done about.
    #[test]
    fn repeats_on_a_closed_card_are_reported_apart_from_live_ones() {
        // The live board's shape: one small live case, one enormous closed one.
        let out = repeat_offers_are_visible(
            &[
                pair("studio-plg", "SP-762", 5),
                closed_pair("desktop", "DESKT-30", 315),
            ],
            1856,
            4,
        );
        assert_eq!(out[0].status, Status::Fail, "a live pair still fails");
        let d = format!("{:?}", out[0]);
        assert!(
            d.contains("worst 5x"),
            "the worst LIVE case leads, not the closed one: {d}"
        );
        assert!(
            !d.contains("worst 315x"),
            "a closed card must not set the headline: {d}"
        );
        assert!(d.contains("STILL LIVE"), "{d}");

        let ev = &out[0].evidence;
        assert_eq!(ev["over_threshold_live"], serde_json::json!(1), "{ev}");
        assert_eq!(ev["over_threshold_closed"], serde_json::json!(1), "{ev}");
        assert_eq!(ev["closed_claims"], serde_json::json!(315), "{ev}");
        assert_eq!(ev["live"][0]["card"], serde_json::json!("SP-762"), "{ev}");
        // SHOWN, NOT DROPPED. The closed pairs stay in the payload: a reader has
        // to be able to see the burst happened and see that it ended.
        assert_eq!(
            ev["closed"][0]["card"],
            serde_json::json!("DESKT-30"),
            "{ev}"
        );
    }

    /// ALL-CLOSED PASSES, AND SAYS WHY (AMUX-4541).
    ///
    /// "nothing is cycling" and "the cycling stopped when the cards closed" are
    /// different facts about the fleet, and a bare pass reports the first while
    /// meaning the second.
    #[test]
    fn a_window_of_only_closed_repeats_passes_with_the_history_still_visible() {
        let out = repeat_offers_are_visible(
            &[
                closed_pair("desktop", "DESKT-30", 315),
                closed_pair("desktop", "DESKT-31", 302),
            ],
            1856,
            4,
        );
        assert_eq!(
            out[0].status,
            Status::Pass,
            "no live card is being re-offered"
        );
        let ev = &out[0].evidence;
        assert_eq!(ev["over_threshold_live"], serde_json::json!(0), "{ev}");
        assert_eq!(ev["over_threshold_closed"], serde_json::json!(2), "{ev}");
        assert_eq!(ev["closed_claims"], serde_json::json!(617), "{ev}");
        assert!(
            ev["closed_note"]
                .as_str()
                .unwrap_or_default()
                .contains("cannot be re-offered"),
            "a pass that had 617 claims behind it must explain itself: {ev}"
        );
    }

    /// AF-543. The failing arm must NAME the pairs, because the remedy is a
    /// human decision about a specific lane's queue and a bare count cannot be
    /// acted on.
    #[test]
    fn a_cycled_card_is_named_with_its_lane_and_its_count() {
        let bad = repeat_offers_are_visible(
            &[
                pair("backend", "BACKE-3550", 9),
                pair("mvs-research", "MR-111", 8),
            ],
            1027,
            4,
        );
        assert_eq!(bad[0].status, Status::Fail);
        let d = format!("{:?}", bad[0]);
        assert!(
            d.contains("backend/BACKE-3550 9x"),
            "must name lane, card and count: {d}"
        );
        assert!(
            d.contains("of 1027"),
            "a count with no denominator is not a finding: {d}"
        );
        assert!(
            d.contains("worst 9x"),
            "the worst case is the one that argues: {d}"
        );
    }

    /// It REPORTS. If this ever starts telling the drain what to do, the wording
    /// is the first thing that will drift, so it is pinned.
    #[test]
    fn it_says_it_is_a_report_and_points_at_the_open_decision() {
        let bad = repeat_offers_are_visible(&[pair("backend", "BACKE-3550", 9)], 1027, 4);
        let d = format!("{:?}", bad[0]);
        assert!(d.contains("REPORTS only"), "{d}");
        assert!(
            d.contains("AF-514"),
            "the open decision must be named, not implied: {d}"
        );
    }

    /// THE CONTROL, and the one that matters: a healthy fleet must PASS, and its
    /// pass must still carry the population. Without this the check is
    /// satisfiable by always failing, and "0 pairs over threshold" would be
    /// indistinguishable from "no claim events were readable" (ethos rule 4).
    #[test]
    fn a_clean_fleet_passes_and_still_says_what_it_counted() {
        let ok = repeat_offers_are_visible(&[], 1027, 4);
        assert_eq!(ok[0].status, Status::Pass);
        let d = format!("{:?}", ok[0]);
        assert!(
            d.contains("1027"),
            "a pass must publish the population it looked at: {d}"
        );
        // ...and the threshold, or a later reader cannot tell whether the zero
        // means "nothing cycled" or "the bar was set impossibly high".
        assert!(d.contains("threshold"), "{d}");
    }
}

#[cfg(test)]
mod served_commit_tests {
    use super::*;

    fn lag(behind: i64, age: i64) -> DeployLag {
        DeployLag {
            served: "2c375773aaaaaaaa".into(),
            origin_head: "888eaa71bbbbbbbb".into(),
            behind,
            oldest_unserved_age_s: age,
            age_source: "origin_reflog_arrival".into(),
            gate_hold: None,
            target_wait_s: None,
            restart_pending: None,
            target_is_served: false,
            gate_verdict: None,
            gate_target: None,
        }
    }

    /// AF-1099: behind past the threshold, but the gate's green target is the
    /// served commit, so the newer commits are still in CI. Not a builder stall;
    /// with no target named at all, the age rule still fails.
    #[test]
    fn the_worker_launcher_must_be_an_allowed_developer_tool() {
        let tmux = "/usr/local/Cellar/tmux/3.6a/bin/tmux".to_string();
        let run = |rows: &[(&str, i64)]| worker_launcher_is_developer_tool(Ok((tmux.clone(),
            rows.iter().map(|(c, a)| (c.to_string(), *a)).collect())))[0].clone();
        assert_eq!(run(&[(&tmux, 2)]).status, Status::Pass);
        assert_eq!(run(&[(&tmux, 0)]).status, Status::Fail, "listed but turned off");
        let old = run(&[("/usr/local/Cellar/tmux/3.5/bin/tmux", 2)]);
        assert_eq!(old.status, Status::Fail, "the previous tmux version's entry does not cover this one");
        assert!(old.observed.contains("Developer Tools") && old.observed.contains(&tmux), "{}", old.observed);
        assert_eq!(worker_launcher_is_developer_tool(Err("TCC.db is not readable".into()))[0].status, Status::Unknown);
    }

    #[test]
    fn lag_while_the_served_commit_is_the_green_target_is_ci_not_a_stall() {
        let mut ci = lag(1, 1811);
        ci.target_is_served = true;
        assert_eq!(served_commit_is_current(Some(&ci), "", 1800)[0].status, Status::Pass);
        assert_eq!(served_commit_is_current(Some(&lag(1, 1811)), "", 1800)[0].status, Status::Fail,
            "no target named: the age rule still applies");
    }

    #[test]
    fn a_version_row_without_its_blob_fails_and_an_unread_store_is_unknown() {
        let ok = versions_rows_have_blobs(Ok((3, 3, vec![])));
        assert_eq!(ok[0].status, Status::Pass);
        assert_eq!(ok[0].evidence["n_considered"], 3);
        let gone = versions_rows_have_blobs(Ok((3, 5, vec![(9, "file:/x.md".into(), "ab".into())])));
        assert_eq!(gone[0].status, Status::Fail);
        assert_eq!(gone[0].evidence["missing"], 1);
        assert_eq!(gone[0].evidence["capped"], true);
        assert_eq!(gone[0].evidence["examples"][0]["asset"], "file:/x.md");
        assert_eq!(versions_rows_have_blobs(Err("locked".into()))[0].status, Status::Unknown);
    }

    /// AF-1582: a red main holding deploys passes as CI in progress for an
    /// hour, then fails on its own and names the hold, even though the served
    /// commit is the newest green one.
    #[test]
    fn a_red_main_holding_deploys_past_an_hour_fails_and_names_the_hold() {
        let gate = serde_json::json!({"verdict": "ci_gate_held_back", "tip": "f11341d00f13",
            "tip_state": "failure", "target": "8991a0fce82d4909", "held": 6});
        let mut l = lag(6, 3_000);
        l.served = "8991a0fce82d".into();
        l.target_is_served = true;
        l.gate_hold = gate_hold_reason(&gate, &l.served);
        assert!(l.gate_hold.is_some());
        assert_eq!(served_commit_is_current(Some(&l), "", 1_800)[0].status, Status::Pass,
            "under the red-hold limit it is CI in progress");
        l.oldest_unserved_age_s = 3_601;
        let r = served_commit_is_current(Some(&l), "", 1_800);
        assert_eq!(r[0].status, Status::Fail, "{:?}", r[0]);
        assert!(r[0].observed.contains("the 6 newer commit(s)") && r[0].observed.contains("3600s a red main"),
            "{}", r[0].observed);
        assert_eq!(r[0].evidence["red_hold_threshold_s"], 3_600);
    }

    /// AF-1055: 1849 s behind at 07:45 on 2026-10-30, but the green target had
    /// been named about a minute earlier; the rest was CI. A green target the
    /// builder has had for under the threshold passes; past it, the builder is
    /// named with how long it has had something to ship.
    #[test]
    fn the_builder_is_judged_by_how_long_its_green_target_has_waited() {
        let gate = serde_json::json!({"verdict": "ci_gate_held_back", "tip": "7dbe662fc553",
            "tip_state": "pending", "target": "2cedcd642f5841ce31d270e7e7cee5ba6b0e53f5",
            "target_since": 1_000, "held": 1});
        let served = "219050158e0b";
        assert_eq!(target_wait_s(&gate, served, 1_060), Some(60));
        assert_eq!(target_wait_s(&gate, "2cedcd642f58", 1_060), None, "target already served");
        assert_eq!(target_wait_s(&serde_json::json!({"target": "2cedcd642f58"}), served, 1_060), None,
            "a gate file from before target_since says nothing");

        let mut l = lag(4, 1_849);
        l.served = served.into();
        l.gate_hold = gate_hold_reason(&gate, served);
        assert_eq!(l.gate_hold, None, "an unshipped target is the builder's");
        l.target_wait_s = target_wait_s(&gate, served, 1_060);
        let r = served_commit_is_current(Some(&l), "", 1_800);
        assert_eq!(r[0].status, Status::Pass, "{:?}", r[0]);
        assert_eq!(r[0].evidence["target_wait_s"], 60);

        l.target_wait_s = Some(1_801);
        let late = served_commit_is_current(Some(&l), "", 1_800);
        assert_eq!(late[0].status, Status::Fail);
        assert!(late[0].observed.contains("green commit to ship for 1801s"), "{}", late[0].observed);
    }

    /// AF-1028: past the threshold, a freshly installed newer build is a
    /// restart in progress (pass, and says so); without one it still fails.
    #[test]
    fn an_installed_build_awaiting_its_restart_is_not_a_stall() {
        let mut l = lag(4, 1_814);
        assert_eq!(served_commit_is_current(Some(&l), "", 1_800)[0].status, Status::Fail);
        l.restart_pending = Some("build 262909fcc installed 46s ago".into());
        l.gate_verdict = Some("ci_gate_held_back".into());
        l.gate_target = Some("262909fcc".into());
        let r = served_commit_is_current(Some(&l), "", 1_800);
        assert_eq!(r[0].status, Status::Pass, "{:?}", r[0]);
        assert_eq!(r[0].evidence["restart_pending"], "build 262909fcc installed 46s ago");
        // AF-1121: the gate's own state rides in the evidence.
        assert_eq!((r[0].evidence["gate_verdict"].as_str(), r[0].evidence["gate_target"].as_str()),
            (Some("ci_gate_held_back"), Some("262909fcc")));
    }

    /// 2026-10-24: 27 hours failing, 73 behind, and the text pointed at the
    /// builder log while the gate file said main was red. A hold names the
    /// gate and CI; a lag with no hold keeps pointing at the builder.
    #[test]
    fn a_gate_hold_names_ci_and_not_the_builder() {
        let gate = serde_json::json!({"verdict": "ci_gate_no_green", "tip": "210066e2d0a5bd6a",
            "tip_state": "red", "target": "", "held": 40});
        let mut l = lag(73, 97_067);
        l.gate_hold = gate_hold_reason(&gate, &l.served);
        let held = served_commit_is_current(Some(&l), "", 1_800);
        assert_eq!(held[0].status, Status::Fail);
        let o = &held[0].observed;
        assert!(o.contains("CI gate is holding") && o.contains("210066e2d0a5") && o.contains("red"), "{o}");
        assert!(!o.contains("cargo_build_backoff"), "a hold is not a builder fault: {o}");

        let plain = served_commit_is_current(Some(&lag(73, 97_067)), "", 1_800);
        assert!(plain[0].observed.contains("cargo_build_backoff"), "{}", plain[0].observed);

        for not_held in [
            serde_json::json!({"verdict": "ci_gate_green", "target": "abc"}),
            serde_json::json!({}),
        ] {
            assert_eq!(gate_hold_reason(&not_held, "2c375773aaaaaaaa"), None, "{not_held}");
        }
    }

    /// AMUX-6540: serving the newest green commit while newer ones wait on CI
    /// is a hold (held_back with target == served); a green target the server
    /// has NOT shipped is still the builder's; no_rollback is always a hold.
    #[test]
    fn a_held_back_gate_on_the_served_commit_is_a_hold_and_an_unshipped_target_is_not() {
        let served = "19d1dcf1223c";
        let held = serde_json::json!({"verdict": "ci_gate_held_back", "tip": "2698a2b9e3ca789c",
            "tip_state": "pending", "target": "19d1dcf1223cdf6ad195c0561d5b25192d8f0000", "held": 28});
        let why = gate_hold_reason(&held, served).expect("serving the newest green is a CI hold");
        assert!(why.contains("19d1dcf1223c") && why.contains("28 newer") && why.contains("pending"), "{why}");
        let mut l = lag(28, 12_930);
        l.served = served.into();
        l.gate_hold = Some(why);
        let r = served_commit_is_current(Some(&l), "", 1_800);
        assert!(!r[0].observed.contains("cargo_build_backoff"), "not the builder: {}", r[0].observed);

        let unshipped = serde_json::json!({"verdict": "ci_gate_held_back", "tip": "2698a2b9e3ca",
            "tip_state": "pending", "target": "ee4541f1426442fb", "held": 2});
        assert_eq!(gate_hold_reason(&unshipped, served), None, "a newer green target unshipped is the builder's");

        let no_rollback = serde_json::json!({"verdict": "ci_gate_no_rollback", "tip": "7ff7d7871596",
            "tip_state": "red", "target": "aaaaaaaaaaaa", "held": 3});
        assert!(gate_hold_reason(&no_rollback, served).is_some());
        let clear = serde_json::json!({"verdict": "ci_gate_clear", "tip": served, "tip_state": "green", "target": served});
        assert_eq!(gate_hold_reason(&clear, served), None);
    }

    /// THE AMUX-4947 PAIR, which is the whole reason this check exists.
    ///
    /// Through that wedge the builder log was FRESH — 92 cargo_build_backoff
    /// lines at ~60s — so `builder_is_ticking` passed continuously, while the
    /// served commit sat frozen and origin/main was four commits ahead. The two
    /// checks must disagree on exactly that input, or the new one has not added
    /// an input and is just the old one wearing a second name.
    #[test]
    fn a_ticking_builder_that_ships_nothing_passes_one_check_and_fails_this_one() {
        // Fresh log: the old check is happy, and must stay happy — its own
        // negative control (the 59-missed-cycle replay) still tests what it
        // tests.
        let ticking =
            builder_has_ticked_recently(Some(30.0), BUILDER_INTERVAL_S, BUILDER_MAX_INTERVALS);
        assert_eq!(
            ticking[0].status,
            Status::Pass,
            "a fresh builder log is not the fault"
        );

        // Same moment, the question it cannot ask: four commits behind for
        // longer than a build takes.
        let stalled = served_commit_is_current(Some(&lag(4, 6 * 3600)), "", 1_800);
        assert_eq!(stalled[0].status, Status::Fail);
        let observed = stalled[0].observed.clone();
        assert!(
            observed.contains("2c375773"),
            "name the served sha: {observed}"
        );
        assert!(
            observed.contains("888eaa71"),
            "name origin's sha: {observed}"
        );
        assert!(
            observed.contains("21600s"),
            "name how long it has been behind: {observed}"
        );
    }

    /// A commit landing mid-build is normal and must not fire. Without this the
    /// check would page on every push, which is how a check gets ignored.
    #[test]
    fn a_commit_mid_build_does_not_fire() {
        let fresh = served_commit_is_current(Some(&lag(1, 60)), "", 1_800);
        assert_eq!(fresh[0].status, Status::Pass);
        // ...and the boundary itself is a pass, not a fail: "a build is given
        // 1800s" must mean 1800 is still inside the allowance.
        let boundary = served_commit_is_current(Some(&lag(1, 1_800)), "", 1_800);
        assert_eq!(boundary[0].status, Status::Pass);
        let over = served_commit_is_current(Some(&lag(1, 1_801)), "", 1_800);
        assert_eq!(over[0].status, Status::Fail);
    }

    /// Up to date is a pass, and it must say what it compared.
    #[test]
    fn a_current_build_passes_and_publishes_both_shas() {
        let out = served_commit_is_current(Some(&lag(0, 0)), "", 1_800);
        assert_eq!(out[0].status, Status::Pass);
        assert_eq!(out[0].evidence["behind"], json!(0));
        assert_eq!(out[0].evidence["measured"], json!(true));
    }

    /// UNKNOWN, NEVER PASS. An unreadable origin is not a healthy deploy
    /// pipeline — that conflation is exactly what AMUX-4947 cost days to.
    #[test]
    fn an_unreadable_origin_is_unknown_rather_than_healthy() {
        let out = served_commit_is_current(None, "AMUX_REPO_DIR is unset", 1_800);
        assert_eq!(out[0].status, Status::Unknown);
        assert_ne!(out[0].status, Status::Pass);
        assert!(
            out[0].observed.contains("AMUX_REPO_DIR")
                || out[0].expected.contains("AMUX_REPO_DIR")
                || format!("{:?}", out[0]).contains("AMUX_REPO_DIR"),
            "the reason must travel"
        );
    }
}

#[cfg(test)]
mod registered_lane_running_tests {
    use super::*;

    fn lane(name: &str, running: bool, held: Option<HeldWork>) -> LaneRunState {
        LaneRunState {
            name: name.into(),
            is_running: running,
            held,
            registered_age_s: None,
        }
    }

    /// AF-1105: a lane registered moments ago and holding nothing is starting,
    /// not dead. Each half of the grace is pinned: an old lane, or a new one
    /// holding a card, still fails.
    #[test]
    fn a_just_registered_empty_lane_is_not_called_dead() {
        let empty = Some(HeldWork { open: 0, doing: 0 });
        let mut new = lane("new", false, empty);
        new.registered_age_s = Some(120);
        let mut old = lane("old", false, empty);
        old.registered_age_s = Some(NEW_LANE_START_GRACE_S + 1);
        let mut busy = lane("busy", false, Some(HeldWork { open: 1, doing: 0 }));
        busy.registered_age_s = Some(120);
        let out = registered_lanes_are_running(&[new, old, busy]);
        let st = |n: &str| out.iter().find(|r| r.entity_key == n).map(|r| r.status).unwrap();
        assert_eq!(st("new"), Status::Pass, "registered 2 min ago, holds nothing");
        assert_eq!(st("old"), Status::Fail, "past the grace");
        assert_eq!(st("busy"), Status::Fail, "holds a card");
    }

    /// This check shipped with NO tests at all, both arms unpinned.
    #[test]
    fn a_running_lane_passes_and_a_dead_one_fails_naming_itself() {
        let out = registered_lanes_are_running(&[
            lane("amux", true, Some(HeldWork { open: 9, doing: 1 })),
            lane(
                "gs-8-mvs-turbopuffer",
                false,
                Some(HeldWork { open: 12, doing: 0 }),
            ),
        ]);
        assert_eq!(out[0].status, Status::Pass);
        assert_eq!(out[0].entity_key, "amux");
        assert_eq!(out[1].status, Status::Fail);
        assert_eq!(out[1].entity_key, "gs-8-mvs-turbopuffer");
        assert!(out[1].observed.contains("gs-8-mvs-turbopuffer"));
        // A RUNNING lane holding a `doing` card is ordinary work, not a finding.
        assert!(!out[0].observed.contains("CLAIMED"));
    }

    /// AMUX-4949. The verdict must separate a dead registration that is
    /// harmless from one sitting on work nobody will pick up.
    #[test]
    fn a_dead_lane_says_whether_it_is_sitting_on_claimed_work() {
        let claimed = registered_lanes_are_running(&[lane(
            "gs-5-templates-one-click",
            false,
            Some(HeldWork { open: 1, doing: 1 }),
        )]);
        assert!(
            claimed[0].observed.contains("CLAIMED AS IN PROGRESS"),
            "a card in `doing` on a dead lane is the harmful case: {}",
            claimed[0].observed
        );

        let queued = registered_lanes_are_running(&[lane(
            "gs-7-single-image",
            false,
            Some(HeldWork { open: 3, doing: 0 }),
        )]);
        assert!(
            queued[0].observed.contains("3 open card(s), none claimed"),
            "{}",
            queued[0].observed
        );
        assert!(!queued[0].observed.contains("CLAIMED"));

        // The CONTROL, and the reason the distinction is worth reporting: two
        // of the six lanes in the measured incident held nothing at all, and
        // the verdict read identically to the ones holding claimed work.
        let empty = registered_lanes_are_running(&[lane(
            "gs-6-bottlenecks",
            false,
            Some(HeldWork { open: 0, doing: 0 }),
        )]);
        assert!(
            empty[0].observed.contains("holds no open cards"),
            "{}",
            empty[0].observed
        );
    }

    /// An UNMEASURED board says nothing, rather than reporting zero.
    ///
    /// `held 0 cards` for a query that never ran reads as "harmless" for a lane
    /// that might be sitting on anything — a zero that means "not measured" is
    /// exactly what ethos rule 4 forbids.
    #[test]
    fn an_unreadable_board_omits_the_clause_instead_of_claiming_zero() {
        let out = registered_lanes_are_running(&[lane("gs-2-rtsp-pipelines", false, None)]);
        assert!(!out[0].observed.contains("holds"), "{}", out[0].observed);
        assert!(!out[0].observed.contains(" 0 "), "{}", out[0].observed);
        assert_eq!(out[0].evidence["held_measured"], json!(false));
        assert_eq!(out[0].evidence["held_open_cards"], json!(null));
    }
}

#[cfg(test)]
mod argv_secret_invariant_tests {
    use super::*;

    /// AMUX-4985: age is the discriminator between an incident and a habit.
    /// Without it a 3d22h exposure and a 90-second agent shell read identically.
    #[test]
    fn the_verdict_states_how_long_the_carrier_has_been_alive() {
        let long = ArgvSecret {
            pid: "1".into(),
            key: "OPENAI_API_KEY".into(),
            value_len: 51,
            age_s: Some(340_800),
            exe: "docker".into(),
            ppid: "77".into(),
            cmd_head: String::new(),
        };
        let r = no_secrets_in_process_argv(&[long], 900);
        let msg = format!("{:?}", r[0]);
        assert!(
            msg.contains("alive 340800s"),
            "age must be in the message: {msg}"
        );
        assert_eq!(r[0].evidence["max_age_s"], serde_json::json!(340_800));
        assert!(msg.contains("docker under pid 77"), "the carrier is named: {msg}");
    }

    /// AMUX-6586: a shell expansion in argv is not a credential.
    #[test]
    fn a_shell_expansion_is_not_a_credential_value() {
        for v in ["$(cat", "$PLANE_TOKEN", "${KEY}", "`cat", "os.path.join(etc,", "\"x\"", "f(x)"] {
            assert!(argv_value_is_expansion(v), "{v}");
        }
        for v in ["sk-abc123", "x$y", "0123456789abcdef", "ghp_AbC.dEf-123_xyz", "eyJhbGciOiJIUzI1NiJ9.e30.sig"] {
            assert!(!argv_value_is_expansion(v), "{v}");
        }
    }

    /// And an unknown age must say so rather than read as zero.
    #[test]
    fn an_unknown_age_is_named_not_silently_zero() {
        let unknown = ArgvSecret {
            pid: "2".into(),
            key: "MIXPEEK_API_KEY".into(),
            value_len: 7,
            age_s: None,
            exe: String::new(),
            ppid: String::new(),
            cmd_head: String::new(),
        };
        let r = no_secrets_in_process_argv(&[unknown], 900);
        let msg = format!("{:?}", r[0]);
        assert!(
            msg.contains("age unknown"),
            "unknown age must be explicit: {msg}"
        );
        assert_eq!(r[0].evidence["max_age_s"], serde_json::Value::Null);
    }

    /// AMUX-6586: the head names the command, and never carries a value.
    #[test]
    fn the_command_head_names_the_carrier_and_masks_every_value() {
        let h = argv_command_head("bash -c export APOLLO_KEY=sk-live-123456 CLAUDE_LOGIN_PASSWORD='hunter2-xyz' && ./deploy.sh --all");
        assert_eq!(h, "bash -c export APOLLO_KEY=<len 14> CLAUDE_LOGIN_PASSWORD=<len 13>");
        assert!(!h.contains("sk-live") && !h.contains("hunter2"), "{h}");
        assert_eq!(argv_command_head("/usr/bin/python3 scripts/sync.py ADMIN_TEST_KEY=abc"), "/usr/bin/python3 scripts/sync.py ADMIN_TEST_KEY=<len 3>");
    }

    fn secret(pid: &str, key: &str, len: usize) -> ArgvSecret {
        ArgvSecret {
            pid: pid.into(),
            key: key.into(),
            value_len: len,
            age_s: None,
            exe: String::new(),
            ppid: String::new(),
            cmd_head: String::new(),
        }
    }

    /// AMUX-4946. Both arms, because a detector that only ever sees zero is
    /// indistinguishable from one that cannot see.
    #[test]
    fn a_clean_box_passes_and_a_leaked_key_fails_naming_pid_and_key() {
        let clean = no_secrets_in_process_argv(&[], 1284);
        assert_eq!(clean[0].status, Status::Pass);
        assert_eq!(clean[0].evidence["n_considered"], json!(1284));

        let leaked = no_secrets_in_process_argv(&[secret("4100", "OPENAI_API_KEY", 164)], 1284);
        assert_eq!(leaked[0].status, Status::Fail);
        let observed = leaked[0].observed.clone();
        assert!(
            observed.contains("OPENAI_API_KEY"),
            "the key must be named: {observed}"
        );
        assert!(
            observed.contains("4100"),
            "the pid must be named: {observed}"
        );
    }

    /// THE SECURITY PROPERTY ITSELF: a detector for leaked secrets must not
    /// become the leak. The verdict and its evidence travel into the invariants
    /// API, the server log and any card autofix files from it, so a value
    /// carried here is a value published three more times.
    #[test]
    fn the_value_never_appears_in_the_verdict_or_its_evidence() {
        const VALUE: &str = "sk-live-THIS-MUST-NEVER-BE-PRINTED";
        // The struct has no field to put it in, which is the design: this test
        // pins that the rendered verdict cannot acquire one either.
        let leaked =
            no_secrets_in_process_argv(&[secret("4100", "OPENAI_API_KEY", VALUE.len())], 1284);
        let rendered = format!(
            "{}{}{}",
            leaked[0].observed, leaked[0].expected, leaked[0].evidence
        );
        assert!(
            !rendered.contains(VALUE),
            "the verdict leaked the value it was reporting"
        );
        assert!(
            !rendered.contains("sk-live"),
            "not even a prefix: {rendered}"
        );
        // The LENGTH does travel, and is what separates a real key from the
        // empty `ANTHROPIC_API_KEY=` an OAuth worker uses to suppress one.
        assert!(
            rendered.contains(&VALUE.len().to_string()),
            "the length is the usable signal"
        );
    }

    /// AMUX-4964. The specimen that proved the scanner needed a tighter shape
    /// than the spawn guard it borrowed from.
    #[test]
    fn a_package_name_that_uppercases_to_contain_token_is_not_a_credential() {
        // The literal specimen: filed within hours of shipping the invariant.
        assert!(!argv_key_is_env_shaped("jsonwebtoken"));
        assert!(!argv_key_is_env_shaped("accessToken"));
        assert!(!argv_key_is_env_shaped("my_secret_thing"));
        // ...and the real ones must still be reached, or the noise fix becomes
        // a blindfold. This is the half that must not rot.
        for real in [
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "ANTHROPIC_API_KEY",
            "PGPASSWORD",
            "K8S_TOKEN_2",
        ] {
            assert!(argv_key_is_env_shaped(real), "{real} is an env var name");
        }
        assert!(!argv_key_is_env_shaped(""));
        assert!(
            !argv_key_is_env_shaped("2FA_TOKEN"),
            "an env var cannot start with a digit"
        );
    }

    /// Several pairs on one process are one exposed process, not several.
    #[test]
    fn pairs_and_processes_are_counted_separately() {
        let leaked = no_secrets_in_process_argv(
            &[
                secret("4100", "OPENAI_API_KEY", 164),
                secret("4100", "GOOGLE_API_KEY", 39),
                secret("4771", "ANTHROPIC_API_KEY", 108),
            ],
            900,
        );
        let evidence = &leaked[0].evidence;
        assert_eq!(evidence["pairs"], json!(3));
        assert_eq!(evidence["processes_with_secrets"], json!(2));
    }
}

#[cfg(test)]
mod archived_terminal_tests {
    use super::*;

    fn st(s: &str, n: i64) -> (String, i64) {
        (s.to_string(), n)
    }

    /// AF-544. The breakdown by status is the finding: 273 `todo` and 43 `doing`
    /// are a different problem from 314 `backlog`, and a bare total hides that.
    #[test]
    fn it_breaks_the_count_down_by_status_and_names_the_worst_lane() {
        let bad = archived_cards_are_terminal(
            &[st("backlog", 314), st("todo", 273), st("doing", 43)],
            Some(("amux".to_string(), 147)),
        );
        assert_eq!(bad[0].status, Status::Fail);
        let d = format!("{:?}", bad[0]);
        assert!(
            d.contains("630 archived"),
            "the total must be the sum, not a guess: {d}"
        );
        assert!(
            d.contains("273 todo"),
            "a bare total hides which status is affected: {d}"
        );
        assert!(
            d.contains("amux (147)"),
            "the worst lane must be named to be actionable: {d}"
        );
    }

    /// It must REFUSE the obvious remedy in the message, because bulk-unarchiving
    /// hands `todo` cards to lanes that no longer exist — the stranded-card
    /// defect one check over. A finding that invites the wrong fix is worse than
    /// none.
    #[test]
    fn it_warns_against_the_bulk_unarchive_that_would_strand_the_cards() {
        let bad = archived_cards_are_terminal(&[st("todo", 5)], None);
        let d = format!("{:?}", bad[0]);
        assert!(d.contains("Do NOT bulk-unarchive"), "{d}");
        assert!(
            d.contains("todo_is_reachable_by_dispatch"),
            "name the defect it would create: {d}"
        );
        assert!(
            d.contains("archive_session_issues"),
            "name the cause, or nobody can fix it: {d}"
        );
    }

    /// THE CONTROL: a clean board must PASS. Without it the check is satisfiable
    /// by always failing, and the whole family of these would read as broken.
    #[test]
    fn a_board_with_nothing_archived_mid_flight_passes() {
        let ok = archived_cards_are_terminal(&[], None);
        assert_eq!(ok[0].status, Status::Pass);
        // A missing worst-lane must not crash or fabricate one.
        let d = format!("{:?}", ok[0]);
        assert!(
            d.contains("archived_non_terminal"),
            "the pass still publishes its field: {d}"
        );
    }
}

// ---------------------------------------------------------------------------
// 12. Does an f64 read back from JSON as the f64 that was written? (AF-595)
// ---------------------------------------------------------------------------

/// INCIDENT (AF-595, and ATE-93 three days before it): `check` on main went red
/// on `git_guard`'s `stored_observations_reach_the_actual_guard_without_naming_the_reader`
/// with a stored mtime one ULP below the reported one, 1788887412.419762
/// against 1788887412.4197621. Both times it was filed as a flake, and the
/// first fix (61660487, capture the expected value once instead of recomputing
/// it) removed nothing, because both sides of that assertion already read one
/// variable.
///
/// The cause is `serde_json`'s DEFAULT float parser, which is not correctly
/// rounded: it can land one ULP from the nearest f64 to the decimal it reads.
/// Writing is exact (ryu), so the whole drift is on the read, which is why
/// "capture the value" could not help. Measured on serde_json 1.0.151 over
/// 1,023,542 f64 values sampled across one second at current epoch magnitude,
/// 126,027 (12.3%) came back different from `to_string` -> `from_str`. A test
/// that trips on 12% of clock samples looks exactly like a flake.
///
/// The fix is the `float_roundtrip` feature in the workspace `Cargo.toml`,
/// which takes those 126,027 to 0. This invariant exists because that fix is
/// a Cargo feature: invisible at runtime, deleted by a one-line edit, and its
/// symptom is an intermittent failure in an unrelated module. Every f64 this
/// server round-trips through JSON rides on it -- observed-edit mtimes,
/// `elapsed_s`, ages, latencies, anything stored in `prefs` as a float.
///
/// `pairs` is (written, read back). The caller does the round trip, so this
/// stays a pure comparator and its negative control can inject the drift.
pub fn f64_survives_json_roundtrip(pairs: &[(f64, f64)]) -> Vec<InvariantResult> {
    const ID: &str = "serde.f64_survives_json_roundtrip";
    if pairs.is_empty() {
        return vec![InvariantResult::unknown(
            ID,
            "no probe values were round-tripped. The gatherer produced nothing, \
             so this is not a clean bill of health",
        )];
    }
    let drifted: Vec<&(f64, f64)> = pairs.iter().filter(|(w, r)| w != r).collect();
    if drifted.is_empty() {
        return vec![InvariantResult::pass(ID).evidence(json!({
            "probes": pairs.len(),
            "drifted": 0,
        }))];
    }
    let (wrote, read) = *drifted[0];
    vec![InvariantResult::fail(
        ID,
        format!(
            "all {} probe f64s read back bit-identical from JSON",
            pairs.len()
        ),
        format!(
            "{} of {} drifted; first wrote {wrote:?} and read {read:?} ({} ulp). \
             serde_json's `float_roundtrip` feature is missing from the workspace \
             Cargo.toml, so every f64 this server stores as JSON (observed-edit \
             mtimes, elapsed_s, ages, latencies) can come back one ULP wrong, and \
             the only symptom is an intermittent equality failure somewhere else \
             (AF-595).",
            drifted.len(),
            pairs.len(),
            (read.to_bits() as i64) - (wrote.to_bits() as i64),
        ),
    )
    .evidence(json!({
        "probes": pairs.len(),
        "drifted": drifted.len(),
        "first_wrote": wrote,
        "first_read_back": read,
    }))]
}

#[cfg(test)]
mod f64_roundtrip_tests {
    use super::*;

    /// The two values CI ACTUALLY failed on, as real input rather than a
    /// value picked to break the parser. Without `float_roundtrip` this is
    /// red deterministically; it is the pin on the Cargo.toml line, which
    /// nothing else can fail on (the git_guard test that exposed this only
    /// samples a bad value ~12% of runs).
    #[test]
    fn the_epoch_f64s_ci_failed_on_read_back_unchanged() {
        for probe in [
            1788887412.4197621_f64, // AF-595, stored as ...419762
            1788859526.4033027_f64, // ATE-93, stored as ...403303
        ] {
            let mut m = std::collections::HashMap::new();
            m.insert("mtime", probe);
            let text = serde_json::to_string(&m).unwrap();
            let back: std::collections::HashMap<String, f64> = serde_json::from_str(&text).unwrap();
            assert_eq!(
                back["mtime"].to_bits(),
                probe.to_bits(),
                "serde_json's float_roundtrip feature is off: {probe:?} came back \
                 as {:?} via {text}",
                back["mtime"],
            );
        }
    }

    /// NEGATIVE CONTROL: inject the exact one-ULP drift and require detection,
    /// with both sides named. A comparator on floats that never sees a
    /// mismatch is indistinguishable from one that compares nothing.
    #[test]
    fn one_ulp_of_drift_is_a_failure_that_names_both_values() {
        let wrote = 1788887412.4197621_f64;
        let read = f64::from_bits(wrote.to_bits() - 1);
        let v = f64_survives_json_roundtrip(&[(1.0, 1.0), (wrote, read)]);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].status, Status::Fail);
        let d = format!("{:?}", v[0]);
        assert!(d.contains("1 of 2 drifted"), "count the population: {d}");
        assert!(d.contains("-1 ulp"), "name the distance: {d}");
        assert!(d.contains("float_roundtrip"), "name the remedy: {d}");
        assert!(
            d.contains("1788887412.4197621"),
            "name what was written: {d}"
        );
    }

    /// THE CONTROL: exact pairs pass, and the pass still publishes its
    /// denominator so a green cannot be read off an empty probe.
    #[test]
    fn exact_pairs_pass_and_publish_the_population() {
        let v =
            f64_survives_json_roundtrip(&[(1.5, 1.5), (1788887412.4197621, 1788887412.4197621)]);
        assert_eq!(v[0].status, Status::Pass);
        // Read the evidence FIELD, not the Debug string. The first draft of
        // this line grepped `"probes": 2` out of `{:?}`, which renders as
        // `Number(2)`, so it failed on a correct pass.
        assert_eq!(v[0].evidence["probes"], 2, "{:?}", v[0].evidence);
        assert_eq!(v[0].evidence["drifted"], 0, "{:?}", v[0].evidence);
    }

    /// An empty probe list is NOT a pass. It means the gatherer did not run,
    /// and the module's first rule is that Unknown is not Pass.
    #[test]
    fn no_probes_is_unknown_not_pass() {
        let v = f64_survives_json_roundtrip(&[]);
        assert_eq!(v[0].status, Status::Unknown);
    }
}

/// Negative controls for `builder_has_ticked_recently` (AMUX-4809), per this
/// file's own rule that a check never demonstrated failing is not a valid
/// health check (AMUX-2624).
#[cfg(test)]
mod builder_tick_tests {
    use super::*;

    const INTERVAL: f64 = 60.0;
    const MAX: f64 = 10.0;

    /// THE NEGATIVE CONTROL: the real outage, replayed. launchd missed 59
    /// consecutive 60s cycles on 2026-09-18 and nothing anywhere said so.
    #[test]
    fn the_fifty_nine_missed_cycles_are_reported() {
        let out = builder_has_ticked_recently(Some(59.0 * INTERVAL), INTERVAL, MAX);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].status,
            Status::Fail,
            "the outage this check exists for must FAIL it; got {:?}",
            out[0].status
        );
        let seen = format!("{:?}", out[0]);
        assert!(
            seen.contains("59") || seen.contains("3540"),
            "the failure must carry the observed staleness so a reader can act: {seen}"
        );
    }

    /// AMUX-4923. THE MESSAGE MUST NOT CLAIM WHAT THIS FUNCTION CANNOT SEE.
    ///
    /// Its only argument is `log_age_s`. The failure text used to close with
    /// "deploys stop silently and /health commit stops moving", which is a
    /// statement about deploy progress that no input here can establish, and
    /// the two come apart in the direction that costs the most.
    ///
    /// Measured 2026-09-22: through the AMUX-4947 wedge the builder emitted 92
    /// `cargo_build_backoff` lines at ~60s intervals, so its log was fresh and
    /// this check PASSED, while /health sat frozen at 2c375773 and origin/main
    /// moved four commits ahead. Days of total deploy outage under a green tick.
    #[test]
    fn the_failure_says_only_what_log_age_establishes() {
        let out = builder_has_ticked_recently(Some(59.0 * INTERVAL), INTERVAL, MAX);
        let seen = format!("{:?}", out[0]);
        assert!(
            !seen.contains("deploys stop silently"),
            "this check sees log age and nothing else; it must not assert that deploys \
             stopped: {seen}"
        );
        assert!(
            seen.contains("not evidence that deploys are landing"),
            "a reader has to be told what a PASS does NOT mean, or a fresh log is taken as \
             a healthy pipeline, which is exactly how AMUX-4947 stayed invisible: {seen}"
        );
    }

    /// The other arm. Without this, an always-fail implementation passes the
    /// test above and pages on every healthy tick until someone mutes it.
    #[test]
    fn a_builder_that_just_ticked_is_quiet() {
        for age in [0.0, 1.0, INTERVAL, INTERVAL * (MAX - 0.1)] {
            let out = builder_has_ticked_recently(Some(age), INTERVAL, MAX);
            assert_eq!(out.len(), 1);
            assert_eq!(
                out[0].status,
                Status::Pass,
                "age {age}s is within {MAX} x {INTERVAL}s and must not fire"
            );
        }
    }

    /// A long cargo build can leave the log untouched for minutes. The
    /// threshold is loose ON PURPOSE, because a check that cries wolf gets
    /// muted and the next outage is silent again.
    #[test]
    fn a_slow_build_just_under_the_budget_does_not_fire() {
        let just_under = INTERVAL * MAX - 1.0;
        assert_eq!(
            builder_has_ticked_recently(Some(just_under), INTERVAL, MAX)[0].status,
            Status::Pass
        );
        let just_over = INTERVAL * MAX + 1.0;
        assert_eq!(
            builder_has_ticked_recently(Some(just_over), INTERVAL, MAX)[0].status,
            Status::Fail,
            "the boundary must be a boundary, not a suggestion"
        );
    }

    /// Unmeasured is not healthy. A missing log is exactly the state a
    /// never-started builder leaves behind, and reporting Pass for it would
    /// make this check assert the thing it cannot see.
    #[test]
    fn an_unmeasurable_log_is_unknown_not_pass() {
        for bad in [None, Some(f64::NAN), Some(-1.0)] {
            let out = builder_has_ticked_recently(bad, INTERVAL, MAX);
            assert_eq!(out.len(), 1, "an unmeasured probe must still SAY so");
            assert_eq!(
                out[0].status,
                Status::Unknown,
                "input {bad:?} is unobserved, and Unknown is not Pass"
            );
        }
        assert_eq!(
            builder_has_ticked_recently(Some(10.0), 0.0, MAX)[0].status,
            Status::Unknown,
            "a zero interval cannot produce a budget, so it is unmeasured"
        );
    }
}

#[cfg(test)]
mod shared_config_tests {
    use super::*;

    #[test]
    fn a_bare_or_worktree_shared_config_fails_and_names_its_fix() {
        let ok = shared_config_is_not_bare("/r/.git/config", Some("[core]\n\tbare = false\n[remote \"origin\"]\n\tbare = true\n"));
        assert_eq!(ok.status, Status::Pass, "core.bare=false passes; a bare key outside [core] is ignored");
        let bare = shared_config_is_not_bare("/r/.git/config", Some("[core]\n\tbare = true\n"));
        assert_eq!(bare.status, Status::Fail);
        assert!(bare.observed.contains("git config --file /r/.git/config core.bare false"), "{}", bare.observed);
        let wt = shared_config_is_not_bare("/r/.git/config", Some("[core]\n\tworktree = /tmp/x\n"));
        assert_eq!(wt.status, Status::Fail);
        assert!(wt.observed.contains("--unset core.worktree") && !wt.observed.contains("core.bare false"), "{}", wt.observed);
        assert_eq!(shared_config_is_not_bare("/r/.git/config", None).status, Status::Unknown);
    }
}
