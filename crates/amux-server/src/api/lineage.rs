//! Where an artifact came from and where it is used (VISION.md A19; the rules are `amux_core::lineage`).
//!
//! `GET /api/access/{id}/lineage` answers both ways for whoever may read it, back to the message that started
//! it. Each thing on the way is asked about for this caller, and what they may not open is only said to be
//! there. Whoever may share an artifact hears that it is used somewhere they cannot open; others who can read
//! it do not, since that would tell them of work that is not theirs.
//!
//! A store records a link in the write that makes the thing (`record`). An app that shows one artifact inside
//! another says so with `POST /api/access/{id}/used` `{"in": "<artifact>"}`, and takes it back with DELETE.
//!
//! Log signal: `lineage_walked` with how long it took, `lineage_linked`.

use super::access::{self, No, Res};
use super::AppState;
use amux_core::access::{Caller, Verb};
use amux_core::lineage::{follow, How, Link, Trail, Way};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Instant;

const MOST: usize = 500;
const FARTHEST: u32 = 50;
const OUTSIDE: &str = "outside:";

/// The parent of something read in from a file amux did not make, by what the file held.
pub(super) fn outside(bytes: &[u8]) -> String {
    format!("{OUTSIDE}{}", super::app_release::digest(bytes))
}

/// Keep a link, in the write that makes it true. Saying it again changes nothing.
pub(super) fn record(conn: &Connection, child: &str, parent: &str, how: How, by: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO _amux_lineage (child, parent, how, by, trace, at) VALUES (?1,?2,?3,?4,?5,?6)",
        params![child, parent, how.as_str(), by, super::trace::current().map(|t| t.trace_id), access::now()],
    )?;
    Ok(())
}

/// Take back what a thing came from, when the thing itself is taken back.
pub(super) fn forget(conn: &Connection, child: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM _amux_lineage WHERE child=?1", [child])?;
    Ok(())
}

fn links(conn: &Connection, of: &[String], way: Way) -> rusqlite::Result<Vec<Link>> {
    let mut all = vec![];
    for some in of.chunks(200) {
        let marks = vec!["?"; some.len()].join(",");
        let end = if way == Way::Up { "child" } else { "parent" };
        // One more than can be shown, so a cut trail is known to be cut.
        let sql = format!("SELECT child, parent, how, at FROM _amux_lineage WHERE {end} IN ({marks}) LIMIT {}", MOST * 2 + 1);
        let mut q = conn.prepare_cached(&sql)?;
        let rows = q.query_map(params_from_iter(some), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)))?;
        for row in rows {
            let (child, parent, how, at) = row?;
            if let Some(how) = How::ALL.into_iter().find(|h| h.as_str() == how) {
                all.push(Link { child, parent, how, at });
            }
        }
    }
    Ok(all)
}

fn trail(conn: &Connection, c: &Caller, id: &str, way: Way) -> Res<Trail> {
    Ok(follow(id, way, MOST, FARTHEST, |of| links(conn, of, way), |to| to.starts_with(OUTSIDE) || may_read(conn, c, to))?)
}
fn may_read(conn: &Connection, c: &Caller, id: &str) -> bool {
    matches!(access::find(conn, id), Ok(Some(e)) if access::decide(conn, c, &e.artifact, Verb::Read).is_ok())
}

/// Who made it, for whom and when. The message it began with is the owner's to see.
fn origin(conn: &Connection, id: &str, owner: bool) -> Res<Value> {
    let (by, whom, trace, at): (String, Option<String>, Option<String>, i64) = conn.query_row(
        "SELECT created_by, created_for, trace, created_at FROM _amux_artifacts WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let mut o = json!({ "by": by, "for": whom, "at": at });
    if owner {
        let msg: Option<i64> = match &trace {
            // The columns are added when the first message is kept.
            Some(t) if conn.prepare("SELECT trace_id FROM cmd_history LIMIT 0").is_ok() => conn
                .prepare_cached("SELECT id FROM cmd_history WHERE trace_id=?1 ORDER BY ts, id LIMIT 1")?.query_row([t], |r| r.get(0)).optional()?,
            _ => None,
        };
        o["message"] = json!(msg.map(|n| format!("MSG-{n}")));
        o["trace"] = json!(trace);
    }
    Ok(o)
}

fn told(conn: &Connection, t: &Trail, owner: bool) -> Res<Vec<Value>> {
    t.steps.iter().map(|s| {
        let from_outside = s.id.starts_with(OUTSIDE);
        let mut v = json!({ "far": s.far, "from": s.from, "how": s.how, "at": s.at });
        if from_outside {
            v["name"] = json!("a file from outside amux");
        } else if let Some(e) = access::find(conn, &s.id)? {
            v["id"] = json!(e.artifact.id);
            v["kind"] = json!(e.artifact.kind);
            v["alias"] = json!(e.alias);
            v["made"] = origin(conn, &s.id, owner)?;
        }
        Ok(v)
    }).collect()
}

pub(super) async fn show(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    access::reading(&state, move |conn| {
        let t = Instant::now();
        let c = access::caller(conn, &headers)?;
        let e = access::find(conn, &id)?.ok_or_else(No::gone)?;
        access::decide(conn, &c, &e.artifact, Verb::Read).map_err(|_| No::gone())?;
        let owner = headers.get("x-amux-internal-owner-proof").is_some();
        let key = &e.artifact.id;
        let (up, down) = (trail(conn, &c, key, Way::Up)?, trail(conn, &c, key, Way::Down)?);
        let shares = access::decide(conn, &c, &e.artifact, Verb::Share).is_ok();
        let out = json!({
            "id": key, "kind": e.artifact.kind, "alias": e.alias, "made": origin(conn, key, owner)?, "measured": true,
            "came_from": { "steps": told(conn, &up, owner)?, "hidden": up.hidden, "cut": up.cut },
            "used_by": { "steps": told(conn, &down, owner)?, "hidden": shares.then_some(down.hidden), "cut": down.cut },
        });
        tracing::debug!(artifact = %key, ms = t.elapsed().as_millis() as u64, up = up.steps.len(), down = down.steps.len(), measured = true, n_considered = up.steps.len() + down.steps.len(), verdict = "lineage_walked", "a lineage was read");
        Ok(Json(out))
    }).await.into_response()
}

#[derive(Deserialize)]
pub(super) struct Where {
    #[serde(rename = "in")]
    holder: String,
}

/// Both ends, once the caller may read the one and change the other.
fn ends(conn: &Connection, headers: &HeaderMap, id: &str, holder: &str) -> Res<(String, String, String)> {
    let c = access::caller(conn, headers)?;
    let get = |name: &str, verb| -> Res<String> {
        let e = access::find(conn, name)?.ok_or_else(No::gone)?;
        Ok(access::allow(conn, &c, &e.artifact.id, e.artifact.kind, verb)?.artifact().id.clone())
    };
    let (held, holder) = (get(id, Verb::Read)?, get(holder, Verb::Change)?);
    if held == holder {
        return Err(No::bad("a thing cannot hold itself"));
    }
    Ok((held, holder, access::named(&c)))
}

pub(super) async fn used(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Json(w): Json<Where>) -> Response {
    access::writing(&state, "artifact", move |conn| {
        let (held, holder, by) = ends(conn, &headers, &id, &w.holder)?;
        record(conn, &holder, &held, How::Holds, &by)?;
        tracing::info!(held = %held, holder = %holder, by = %by, measured = true, n_considered = 1, verdict = "lineage_linked", "one artifact now holds another");
        Ok((Json(json!({ "used_in": holder })), held))
    }).await.into_response()
}

pub(super) async fn no_longer_used(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Query(w): Query<Where>) -> Response {
    access::writing(&state, "artifact", move |conn| {
        let (held, holder, _) = ends(conn, &headers, &id, &w.holder)?;
        let n = conn.execute("DELETE FROM _amux_lineage WHERE child=?1 AND parent=?2 AND how='holds'", [&holder, &held])?;
        Ok((Json(json!({ "removed": n })), held))
    }).await.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use tower::ServiceExt;

    struct Desk {
        app: Router,
        state: AppState,
        _guard: super::super::settings::test_env::HomeGuard,
        _dir: tempfile::TempDir,
    }
    impl Desk {
        fn new() -> Desk {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let guard = super::super::settings::test_env::set_home(&home);
            let state = super::super::conversations::tests::test_state(dir.path());
            let app = Router::new().nest("/api/tables", super::super::tables::routes()).nest("/api/streams", super::super::streams::routes()).nest("/api/access", access::routes()).with_state(state.clone());
            Desk { app, state, _guard: guard, _dir: dir }
        }
        /// `who` is empty for the owner, or a member's address.
        async fn call(&self, who: &str, method: &str, uri: &str, body: &str) -> (StatusCode, Value) {
            let b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
            let b = if who.is_empty() { b.header("x-amux-internal-owner-proof", "1") } else { b.header("x-amux-local-member-verified", "1").header("x-amux-local-member-actor", who) };
            let r = self.app.clone().oneshot(b.body(Body::from(body.to_string())).unwrap()).await.unwrap();
            let s = r.status();
            (s, serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap()).unwrap_or(Value::Null))
        }
        /// A stream is the quickest artifact to make.
        async fn make(&self, name: &str) -> String {
            let (s, v) = self.call("", "POST", "/api/streams", &json!({ "app": "shop", "name": name, "fields": [["a", "text"]], "keep_hours": 1, "max_mb": 1 }).to_string()).await;
            assert_eq!(s, StatusCode::CREATED, "{v}");
            v["id"].as_str().unwrap().into()
        }
        async fn hold(&self, held: &str, holder: &str) -> StatusCode {
            self.call("", "POST", &format!("/api/access/{held}/used"), &json!({ "in": holder }).to_string()).await.0
        }
        async fn let_read(&self, id: &str, who: &str) {
            let g = json!({ "artifact": id, "principal": format!("person:{who}"), "verbs": ["read"], "rows": "all", "reason": "test" });
            assert_eq!(self.call("", "POST", "/api/access/grants", &g.to_string()).await.0, StatusCode::CREATED);
        }
        async fn lineage(&self, who: &str, id: &str) -> (StatusCode, Value) {
            self.call(who, "GET", &format!("/api/access/{id}/lineage"), "").await
        }
    }
    fn names(v: &Value, way: &str) -> Vec<String> {
        v[way]["steps"].as_array().unwrap().iter().map(|s| s["alias"].as_str().or(s["name"].as_str()).unwrap().to_string()).collect()
    }
    const SAM: &str = "sam@shop.example";

    #[tokio::test]
    async fn a_clip_says_where_it_is_used_and_the_page_what_it_holds() {
        let d = Desk::new();
        let (clip, repair, page) = (d.make("clip").await, d.make("repair").await, d.make("page").await);
        assert_eq!((d.hold(&clip, &repair).await, d.hold(&repair, &page).await, d.hold(&clip, &repair).await), (StatusCode::OK, StatusCode::OK, StatusCode::OK));
        assert_eq!(names(&d.lineage("", &clip).await.1, "used_by"), ["stream:main/shop.repair", "stream:main/shop.page"]);
        assert_eq!(names(&d.lineage("", &page).await.1, "came_from"), ["stream:main/shop.repair", "stream:main/shop.clip"]);
        assert_eq!(d.call("", "DELETE", &format!("/api/access/{clip}/used?in={repair}"), "").await.1["removed"], json!(1));
        assert!(names(&d.lineage("", &clip).await.1, "used_by").is_empty());
        assert_eq!(d.hold(&clip, &clip).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn nobody_learns_what_they_may_not_open() {
        let d = Desk::new();
        let (clip, payroll, page) = (d.make("clip").await, d.make("payroll").await, d.make("page").await);
        d.hold(&clip, &payroll).await;
        d.hold(&payroll, &page).await;
        assert_eq!(d.lineage(SAM, &clip).await.0, StatusCode::NOT_FOUND);
        d.let_read(&clip, SAM).await;
        d.let_read(&page, SAM).await;
        let (_, v) = d.lineage(SAM, &clip).await;
        assert!(names(&v, "used_by").is_empty());
        assert_eq!(v["used_by"]["hidden"], Value::Null, "nor that there is something");
        assert!(!v.to_string().contains("payroll") && !v.to_string().contains(&payroll) && v["made"].get("message").is_none(), "{v}");
        let (_, v) = d.lineage(SAM, &page).await;
        assert_eq!((names(&v, "came_from").len(), &v["came_from"]["hidden"]), (0, &json!(true)));
        // Reading a thing does not let someone say where it is used, nor put it into what they cannot change.
        assert!(!d.call(SAM, "POST", &format!("/api/access/{clip}/used"), &json!({ "in": page }).to_string()).await.0.is_success());
        assert!(!d.call(SAM, "POST", &format!("/api/access/{payroll}/used"), &json!({ "in": page }).to_string()).await.0.is_success());
    }

    #[tokio::test]
    async fn an_imported_table_knows_its_file_and_its_first_message() {
        let d = Desk::new();
        let ctx = super::super::trace::TraceCtx::mint("request");
        let t = ctx.trace_id.clone();
        let (s, v) = super::super::trace::CURRENT.scope(ctx, d.call("", "POST", "/api/tables/import?app=shop&name=old", "Unit,Cost\n4B,12\n")).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        d.state.store.write_async(move |c| {
            // As session_verbs adds it when the first message is kept.
            _ = c.execute("ALTER TABLE cmd_history ADD COLUMN trace_id TEXT", []);
            c.execute("INSERT INTO cmd_history (id, text, type, session, ts, trace_id) VALUES (77, 'track our repairs', 'user', 'mia', 1, ?1)", [&t])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await.unwrap();
        let (_, v) = d.lineage("", &id).await;
        assert_eq!((names(&v, "came_from"), &v["made"]["message"]), (vec!["a file from outside amux".to_string()], &json!("MSG-77")), "{v}");
        super::super::table_store::discard(&id);
    }
}
