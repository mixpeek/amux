//! Session replay: what a visitor saw, played back. The page records itself with rrweb
//! (MIT) and sends pieces here. What is typed is never sent: every input is masked in the
//! browser, and `data-amux-off` hides a part of the page.
//!
//! Off until a project turns it on, for a share of its visits. Pieces are kept gzipped in
//! analytics' own file for `replay_days`, up to a size a day, so a busy site cannot fill
//! the disk.

use super::*;
use std::io::{Read, Write};

const VISIT_MAX: i64 = 40 * 1024 * 1024;
const SHOW_MAX: usize = 60 * 1024 * 1024;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS replay_parts(project TEXT NOT NULL, session TEXT NOT NULL, tab TEXT NOT NULL, seq INTEGER NOT NULL, at INTEGER NOT NULL, bytes INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY(project, session, tab, seq)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS replays(project TEXT NOT NULL, session TEXT NOT NULL, person TEXT NOT NULL, first INTEGER NOT NULL, last INTEGER NOT NULL, bytes INTEGER NOT NULL, url TEXT NOT NULL, PRIMARY KEY(project, session));
CREATE INDEX IF NOT EXISTS rp_last ON replays(project, last);
";

fn cap_day() -> i64 {
    crate::config::env_string("AMUX_REPLAY_MB_DAY", "1024").parse::<i64>().unwrap_or(1024) * 1024 * 1024
}

fn squeeze(v: &Value) -> std::io::Result<Vec<u8>> {
    let mut z = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
    z.write_all(v.to_string().as_bytes())?;
    z.finish()
}

/// Keep one piece. False when the visit or the day is full.
pub fn keep(c: &Connection, project: &str, v: &Value, now: i64, day_max: i64) -> rusqlite::Result<bool> {
    let g = |k: &str| v[k].as_str().unwrap_or("").chars().take(200).collect::<String>();
    let (session, tab, person) = (g("session"), g("tab"), g("distinct_id"));
    let (Some(events), Some(seq)) = (v["events"].as_array().filter(|a| !a.is_empty()), v["seq"].as_i64()) else { return Ok(true) };
    if session.is_empty() || person.is_empty() {
        return Ok(true);
    }
    let used: i64 = c.query_row("SELECT COALESCE((SELECT bytes FROM replays WHERE project=?1 AND session=?2),0)", params![project, session], |r| r.get(0))?;
    let today: i64 = c.query_row("SELECT COALESCE(SUM(bytes),0) FROM replays WHERE project=?1 AND last>?2", params![project, now - 86_400_000], |r| r.get(0))?;
    if used > VISIT_MAX || today > day_max {
        return Ok(false);
    }
    let data = squeeze(&json!(events)).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    let n = data.len() as i64;
    if c.execute("INSERT OR IGNORE INTO replay_parts(project,session,tab,seq,at,bytes,data) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![project, session, tab, seq, now, n, data])? == 0 {
        return Ok(true);
    }
    // When it happened by the visitor's clock, moved onto ours.
    let at = |e: Option<&Value>| e.and_then(|e| e["timestamp"].as_i64());
    let long = at(events.last()).zip(at(events.first())).map_or(0, |(b, a)| (b - a).clamp(0, 3_600_000));
    let url: String = g("url");
    c.execute("INSERT INTO replays(project,session,person,first,last,bytes,url) VALUES(?1,?2,?3,?4,?5,?6,?7)
        ON CONFLICT(project,session) DO UPDATE SET first=MIN(first,excluded.first), last=MAX(last,excluded.last), bytes=bytes+excluded.bytes, person=excluded.person",
        params![project, session, person, now - long, now, n, url])?;
    Ok(true)
}

pub async fn intake(Extension(db): Extension<Db>, h: HeaderMap, body: axum::body::Bytes) -> Response {
    let r = async {
        let v = intake::decode(&body)?;
        let origin = h.get("origin").and_then(|v| v.to_str().ok()).map(str::to_string);
        let bot = intake::from_bot(&h);
        blocking(move || {
            let Some(p) = store::project_by_key(&db.read()?, v["api_key"].as_str().unwrap_or(""))? else { return Ok(Err(No(StatusCode::UNAUTHORIZED, "key", "amux has no project with this key.".into()))) };
            let b = project_body(&db.read()?, &p)?.unwrap_or_default();
            if b["replay"].as_f64().unwrap_or(0.0) <= 0.0 || sites::refuses(&b, origin.as_deref()) {
                return Ok(Err(No(StatusCode::FORBIDDEN, "replay_off", "Replay is off for this site.".into())));
            }
            if !bot && !db.write(|c| keep(c, &p, &v, now_ms(), cap_day()))? {
                tracing::warn!(project = %p, verdict = "analytics_replay_full", measured = true, n_considered = 1, "a replay piece was dropped: this visit or this day is at its size limit");
                return Ok(Err(No(StatusCode::PAYLOAD_TOO_LARGE, "full", "This visit is at its size limit.".into())));
            }
            Ok(Ok(()))
        }).await?
    }.await;
    intake::cors(match r { Ok(()) => Json(json!({"status": 1})).into_response(), Err(e) => e.into_response() })
}

pub fn prune(c: &Connection, project: &str, days: i64, now: i64) -> rusqlite::Result<usize> {
    let old = now - days.max(1) * 86_400_000;
    c.execute("DELETE FROM replay_parts WHERE project=?1 AND session IN (SELECT session FROM replays WHERE project=?1 AND last<?2 LIMIT 200)", params![project, old])?;
    c.execute("DELETE FROM replays WHERE project=?1 AND last<?2 AND NOT EXISTS(SELECT 1 FROM replay_parts p WHERE p.project=replays.project AND p.session=replays.session)", params![project, old])
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Find {
    person: String,
    /// errors | angry
    with: String,
    before: Option<i64>,
}
/// Recorded visits, newest first, with what happened in each.
pub async fn list(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Q(q): Q<Find>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let list: Vec<Value> = c.prepare("SELECT * FROM (SELECT r.session, COALESCE(a.person,r.person) who, r.first, r.last, r.bytes, r.url,
              (SELECT COUNT(*) FROM events e WHERE e.project=r.project AND e.session=r.session AND e.event='$pageview') views,
              (SELECT COUNT(*) FROM events e WHERE e.project=r.project AND e.session=r.session AND e.event='$autocapture') clicks,
              (SELECT COUNT(*) FROM events e WHERE e.project=r.project AND e.session=r.session AND e.event='$exception') errors,
              (SELECT COUNT(*) FROM events e WHERE e.project=r.project AND e.session=r.session AND e.event='$rageclick') angry
            FROM replays r LEFT JOIN aliases a ON a.project=r.project AND a.anon=r.person WHERE r.project=?1 AND r.last<?2)
            WHERE (?3='' OR who=?3) AND (?4<>'errors' OR errors>0) AND (?4<>'angry' OR angry>0) ORDER BY last DESC LIMIT 100")?
            .query_map(params![p, q.before.unwrap_or(i64::MAX), q.person, q.with], |r| Ok(json!({"session": r.get::<_, String>(0)?, "person": r.get::<_, String>(1)?, "first": r.get::<_, i64>(2)?, "last": r.get::<_, i64>(3)?,
                "bytes": r.get::<_, i64>(4)?, "url": r.get::<_, String>(5)?, "views": r.get::<_, i64>(6)?, "clicks": r.get::<_, i64>(7)?, "errors": r.get::<_, i64>(8)?, "angry": r.get::<_, i64>(9)?})))?.collect::<rusqlite::Result<_>>()?;
        let on = project_body(&c, &p)?.unwrap_or_default()["replay"].as_f64().unwrap_or(0.0);
        Ok(Json(json!({"recordings": list, "percent": on})))
    }).await
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Show {
    /// Leave the recording out: only what happened, in words. What a worker reads.
    brief: Option<String>,
}
/// One visit: its events, and the recording to play.
pub async fn show(Extension(db): Extension<Db>, AxPath((p, s)): AxPath<(String, String)>, Q(q): Q<Show>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let did: Vec<Value> = c.prepare("SELECT ts,event,props FROM events WHERE project=?1 AND session=?2 AND event NOT IN ('$heatmap','$web_vitals') ORDER BY ts LIMIT 500")?.query_map(params![p, s], |r| {
            let v: Value = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
            Ok(json!({"ts": r.get::<_, i64>(0)?, "event": r.get::<_, String>(1)?, "page": v["$pathname"], "text": v["$el_text"], "error": v["$exception_list"][0]["value"]}))
        })?.collect::<rusqlite::Result<_>>()?;
        if q.brief.is_some() {
            return Ok(Ok(Json(json!({"did": did}))));
        }
        let (mut events, mut size, mut cut) = (vec![], 0, false);
        // One tab: rrweb plays one page's story, and the busiest tab is the visit.
        let tab: Option<String> = c.query_row("SELECT tab FROM replay_parts WHERE project=?1 AND session=?2 GROUP BY tab ORDER BY SUM(bytes) DESC LIMIT 1", params![p, s], |r| r.get(0)).optional()?;
        let Some(tab) = tab else { return Ok(Err(No::gone("That recording was not kept."))) };
        let mut st = c.prepare("SELECT data FROM replay_parts WHERE project=?1 AND session=?2 AND tab=?3 ORDER BY seq")?;
        let mut rows = st.query(params![p, s, tab])?;
        while let Some(r) = rows.next()? {
            let z: Vec<u8> = r.get(0)?;
            let mut t = String::new();
            if flate2::read::GzDecoder::new(&z[..]).take(SHOW_MAX as u64).read_to_string(&mut t).is_err() {
                continue;
            }
            size += t.len();
            if size > SHOW_MAX {
                cut = true;
                break;
            }
            if let Ok(Value::Array(a)) = serde_json::from_str(&t) {
                events.extend(a);
            }
        }
        Ok(Ok(Json(json!({"events": events, "did": did, "partial": cut}))))
    }).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visit_is_kept_in_order_once_and_within_its_size() {
        let d = tempfile::tempdir().unwrap();
        let db = Db::new(d.path());
        let part = |seq: i64| json!({"session": "s", "tab": "t", "distinct_id": "a", "seq": seq, "url": "https://x.io/", "events": [{"type": 2, "timestamp": 1000 + seq}, {"type": 3, "timestamp": 5000 + seq}]});
        let put = |v: Value, max| db.write(|c| keep(c, "p", &v, 1_000_000, max)).unwrap();
        assert!(put(part(1), 1 << 30) && put(part(0), 1 << 30) && put(part(1), 1 << 30));
        let c = db.read().unwrap();
        let n = |s: &str| c.query_row(s, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!((n("SELECT COUNT(*) FROM replay_parts"), n("SELECT last-first FROM replays")), (2, 4000));
        assert!(!put(part(2), 1), "over the day's size nothing more is kept");
        db.write(|c| prune(c, "p", 1, 1_000_000 + 2 * 86_400_000)).unwrap();
        assert_eq!((n("SELECT COUNT(*) FROM replay_parts"), n("SELECT COUNT(*) FROM replays")), (0, 0));
    }
}
