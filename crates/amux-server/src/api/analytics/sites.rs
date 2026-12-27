//! A website amux does not host: connected with the snippet, and proven by finding this
//! project's own key on it. And what traffic did around a release, for a live check.

use super::*;
use axum::extract::Query as Ask;
use std::time::Duration;

/// Where a site can put the key when its home page cannot carry the snippet itself
/// (a tag manager adds it later, in the browser).
const FILE: &str = "/.well-known/amux-site.txt";
const MAX_PAGE: usize = 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sites", post(connect))
        .route("/release", get(release))
        .route("/{p}/verify", post(verify))
}

/// `https://www.Example.com/shop?x` is the site `www.example.com`.
pub fn host_of(s: &str) -> Option<String> {
    let s = s.trim();
    let u = reqwest::Url::parse(&if s.contains("://") { s.to_string() } else { format!("https://{s}") }).ok()?;
    let h = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    (matches!(u.scheme(), "http" | "https") && u.username().is_empty() && u.port().is_none() && h.contains('.')
        && h.parse::<std::net::IpAddr>().is_err() && !h.starts_with('[') && h.len() <= 253).then_some(h)
}

/// Whether a browser on `origin` is on this site: the name itself, with or without
/// `www.`, or a name under it.
pub fn same_site(site: &str, origin: &str) -> bool {
    let Some(h) = reqwest::Url::parse(origin).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)) else { return false };
    let root = site.strip_prefix("www.").unwrap_or(site);
    h == root || h.strip_suffix(root).is_some_and(|r| r.ends_with('.'))
}

/// A proven site takes events from its own pages only. The key is public, so before this
/// any page could add to its numbers. A server or an app sends no Origin and is let in:
/// this keeps other websites out, and cannot stop somebody who forges the header.
pub fn refuses(body: &Value, origin: Option<&str>) -> bool {
    match (body["site"].as_str(), body["verified"].as_i64(), origin) {
        (Some(site), Some(_), Some(o)) => !same_site(site, o),
        _ => false,
    }
}

/// A repo as `owner/name`, an https or ssh address, or a folder on this machine. Kept
/// for the pipeline; analytics itself never reads it.
fn repo_ok(r: &str) -> bool {
    r.len() <= 300 && !r.starts_with('-') && !r.chars().any(|c| c.is_whitespace() || c.is_control())
        && !(r.contains("://") && r.split("://").nth(1).is_some_and(|x| x.split('/').next().unwrap_or("").contains(':')))
}

#[derive(Deserialize)]
struct Site {
    site: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    repo: String,
    tz: Option<String>,
}

async fn connect(Extension(db): Extension<Db>, Json(s): Json<Site>) -> Res<Json<Value>> {
    let Some(host) = host_of(&s.site) else { return Err(No::bad("site", "Enter the site's address, like example.com.")) };
    let repo = s.repo.trim().to_string();
    if !repo_ok(&repo) {
        return Err(No::bad("repo", "Enter a repo as owner/name, its address without a password, or a folder."));
    }
    let mut b = json!({"name": "", "tz": host_tz(), "keep_days": 730, "site": host});
    ProjectIn { name: Some(if s.name.trim().is_empty() { host.clone() } else { s.name }), tz: s.tz, keep_days: None, replay: None, replay_days: None, site: None }.onto(&mut b)?;
    if !repo.is_empty() {
        b["repo"] = json!(repo);
    }
    blocking(move || db.write(|c| {
        let old: Option<String> = c.query_row("SELECT id FROM projects WHERE json_extract(body,'$.site')=?1", [&host], |r| r.get(0)).optional()?;
        if old.is_some() {
            return Ok(Err(No(StatusCode::CONFLICT, "connected", format!("{host} is already connected."))));
        }
        let (id, key) = (new_id(12), format!("amx_{}", new_id(32)));
        c.execute("INSERT INTO projects(id,key,body) VALUES(?1,?2,?3)", params![id, key, b.to_string()])?;
        (b["id"], b["key"]) = (json!(id), json!(key));
        tracing::info!(project = %id, site = %host, verdict = "analytics_site_connected", measured = true, n_considered = 1, "an outside site was connected");
        Ok(Ok(Json(json!({"project": b}))))
    })).await?
}

/// One page of the site, following redirects only while they stay on it. Every hop is
/// checked and pinned to a public address, so a site cannot point this at the machine
/// amux runs on.
async fn page(site: &str, path: &str) -> Result<String, String> {
    let mut at = reqwest::Url::parse(&format!("https://{site}{path}")).map_err(|e| e.to_string())?;
    for _ in 0..4 {
        let (h, port) = (at.host_str().unwrap_or("").to_string(), at.port_or_known_default().unwrap_or(443));
        if !same_site(site, at.as_str()) {
            return Err(format!("it sends visitors on to {h}. Connect that address instead"));
        }
        let h2 = h.clone();
        let addr = tokio::task::spawn_blocking(move || crate::api::conversations::public_addr(&h2, port)).await.ok().flatten()
            .ok_or_else(|| format!("{h} has no public address"))?;
        let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).redirect(reqwest::redirect::Policy::none())
            .resolve(&h, addr).user_agent("amux-site-check/1 (+https://amux.io)").build().map_err(|e| e.to_string())?;
        let mut r = client.get(at.clone()).send().await.map_err(|e| if e.is_timeout() { "it did not answer in 10 seconds".to_string() } else { "it could not be reached".to_string() })?;
        if r.status().is_redirection() {
            at = r.headers().get("location").and_then(|v| v.to_str().ok()).and_then(|l| at.join(l).ok()).filter(|u| matches!(u.scheme(), "http" | "https"))
                .ok_or("it answered with a redirect to nowhere")?;
            continue;
        }
        if !r.status().is_success() {
            return Err(format!("it answered {}", r.status().as_u16()));
        }
        let mut body = vec![];
        while body.len() < MAX_PAGE {
            match r.chunk().await {
                Ok(Some(c)) => body.extend_from_slice(&c),
                Ok(None) => break,
                Err(_) => return Err("its page stopped partway".into()),
            }
        }
        return Ok(String::from_utf8_lossy(&body).into_owned());
    }
    Err("it redirects too many times".into())
}

/// Read the site and look for this project's key: in the home page, or in [`FILE`].
async fn verify(Extension(db): Extension<Db>, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    let (d2, i2) = (db.clone(), id.clone());
    let found = blocking(move || {
        let c = d2.read()?;
        Ok(match (project_body(&c, &i2)?, c.query_row("SELECT key FROM projects WHERE id=?1", [&i2], |r| r.get::<_, String>(0)).optional()?) {
            (Some(b), Some(k)) => Some((b, k)),
            _ => None,
        })
    }).await?;
    let Some((body, key)) = found else { return Err(no_project()) };
    let Some(site) = body["site"].as_str().map(str::to_string) else { return Err(No::bad("site", "This project is not a connected site.")) };
    let (home, file) = tokio::join!(page(&site, "/"), page(&site, FILE));
    let has = |r: &Result<String, String>| r.as_ref().is_ok_and(|t| t.contains(&key));
    if !has(&home) && !has(&file) {
        let why = match &home {
            Ok(_) => format!("The snippet is not in the home page of {site} yet. If something adds it later in the browser, put the project key in {FILE} on the site instead."),
            Err(e) => format!("{site} could not be checked: {e}."),
        };
        tracing::info!(project = %id, %site, reached = home.is_ok(), verdict = "analytics_site_unproven", measured = true, n_considered = 2, "a site does not carry its project's key");
        // An earlier proof stands: a site that is down has not changed hands.
        return Ok(Json(json!({"verified": body["verified"], "found": false, "why": why})));
    }
    let now = now_ms();
    tracing::info!(project = %id, %site, by = if has(&home) { "snippet" } else { "file" }, verdict = "analytics_site_proven", measured = true, n_considered = 2, "a site carries its project's key");
    blocking(move || db.write(|c| {
        c.execute("UPDATE projects SET body=json_set(body,'$.verified',?2) WHERE id=?1 AND json_extract(body,'$.site')=?3", params![id, now, site])
    })).await?;
    Ok(Json(json!({"verified": now, "found": true})))
}

#[derive(Deserialize)]
struct Around {
    /// The project's key: what an app or a site already has in its pages.
    key: String,
    /// When the release went live: RFC 3339, or unix seconds or milliseconds.
    at: String,
    #[serde(default)]
    minutes: Option<i64>,
    /// Split what happened since by the version of this flag each person was on.
    #[serde(default)]
    flag: Option<String>,
}

/// The letters a flag's key may have (`flags::Flag::problem`); it becomes part of a JSON path below.
fn flag_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 200 && k.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

fn moment(s: &str) -> Option<i64> {
    match s.trim().parse::<i64>() {
        Ok(n) => Some(if n < 100_000_000_000 { n * 1000 } else { n }),
        // A `+` in a query string arrives as a space.
        Err(_) => chrono::DateTime::parse_from_rfc3339(&s.trim().replace(' ', "+")).ok().map(|t| t.timestamp_millis()),
    }
}

/// Traffic after a release beside the same length of time before it, and the same hours
/// a week earlier. `after` ends now while the window is still open, and the other two are
/// cut to match, so the three can always be compared.
pub fn around(c: &Connection, project: &str, at: i64, minutes: i64, now: i64) -> rusqlite::Result<Value> {
    let len = (minutes * 60_000).min((now - at).max(0));
    let first: Option<i64> = c.query_row("SELECT MIN(ts) FROM events WHERE project=?1", [project], |r| r.get(0))?;
    let errors: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE project=?1 AND event='$exception')", [project], |r| r.get(0))?;
    let span = |from: i64| -> rusqlite::Result<Value> {
        let to = from + len;
        // Before the first event ever, nothing was being counted: that is not zero traffic.
        if first.is_none_or(|f| f > from) {
            return Ok(json!({"from": from, "to": to, "measured": false}));
        }
        c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(e.event='$pageview'),0), COUNT(DISTINCT COALESCE(a.person,e.person)), COALESCE(SUM(e.event='$exception'),0)
             FROM events e LEFT JOIN aliases a ON a.project=e.project AND a.anon=e.person WHERE e.project=?1 AND e.ts>=?2 AND e.ts<?3",
            params![project, from, to],
            |r| Ok(json!({"from": from, "to": to, "measured": true, "events": r.get::<_, i64>(0)?, "views": r.get::<_, i64>(1)?, "visitors": r.get::<_, i64>(2)?,
                // Null when nothing on this project reports errors, so nobody reads silence as health.
                "errors": errors.then_some(r.get::<_, i64>(3)?)})),
        )
    };
    Ok(json!({"at": at, "minutes": minutes, "complete": now >= at + minutes * 60_000, "covered_minutes": len as f64 / 60_000.0,
        "after": span(at)?, "before": span(at - len)?, "week_before": span(at - 7 * 86_400_000)?}))
}

/// What people on each version of a flag did since `at`: the numbers a rollout is judged on. Someone who was
/// shown two versions counts in neither, as in an A/B test. `errors` is null while the project has never sent one.
pub fn by_version(c: &Connection, project: &str, flag: &str, at: i64, now: i64) -> rusqlite::Result<Value> {
    let path = format!("$.\"$feature/{flag}\"");
    let errors: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE project=?1 AND event='$exception')", [project], |r| r.get(0))?;
    let mut st = c.prepare(
        "WITH seen AS (SELECT COALESCE(a.person,e.person) AS who, e.event, CAST(json_extract(e.props,?2) AS TEXT) AS v
           FROM events e LEFT JOIN aliases a ON a.project=e.project AND a.anon=e.person WHERE e.project=?1 AND e.ts>=?3 AND e.ts<=?4 AND json_extract(e.props,?2) IS NOT NULL LIMIT 500000),
         one AS (SELECT who FROM seen GROUP BY who HAVING COUNT(DISTINCT v)=1)
         SELECT v, COUNT(DISTINCT who), SUM(event='$pageview'), SUM(event='$exception'), COUNT(DISTINCT CASE WHEN event='$exception' THEN who END) FROM seen WHERE who IN (SELECT who FROM one) GROUP BY v ORDER BY v")?;
    let mut n = 0;
    let versions: serde_json::Map<String, Value> = st.query_map(params![project, path, at, now], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?.into_iter()
        .map(|(v, people, views, e, broke)| { n += people; (v, json!({"people": people, "views": views, "errors": errors.then_some(e), "people_with_errors": errors.then_some(broke)})) }).collect();
    Ok(json!({"flag": flag, "since": at, "measured": true, "n_considered": n, "versions": versions}))
}

async fn release(Extension(db): Extension<Db>, Ask(q): Ask<Around>) -> Res<Json<Value>> {
    let now = now_ms();
    let Some(at) = moment(&q.at).filter(|t| *t > 0 && *t <= now + 60_000) else { return Err(No::bad("at", "Send the release time as RFC 3339 or a unix time, not in the future.")) };
    let minutes = q.minutes.unwrap_or(60);
    if q.flag.as_deref().is_some_and(|k| !flag_key(k)) {
        return Err(No::bad("flag", "A flag key uses letters, numbers, dashes, dots and underscores."));
    }
    if !(1..=1440).contains(&minutes) {
        return Err(No::bad("minutes", "Compare 1 to 1440 minutes."));
    }
    blocking(move || {
        let c = db.read()?;
        let Some(p) = store::project_by_key(&c, &q.key)? else { return Ok(Err(no_project())) };
        let mut v = around(&c, &p, at, minutes, now)?;
        if let Some(flag) = q.flag.as_deref() {
            v["by_version"] = by_version(&c, &p, flag, at, now.min(at + minutes * 60_000))?;
        }
        v["project"] = json!(p);
        Ok(Ok(Json(v)))
    }).await?
}
