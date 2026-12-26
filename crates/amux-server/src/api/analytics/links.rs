//! Tracked links: what joins a visit to the message or post that caused it.
//!
//! Every link to one of our own connected sites that goes out in a sequence, a direct
//! message or a social post gets `?amx=<token>`. The page still opens at its own address:
//! no redirect and no open pixel, which spam filters mark down and mail scanners trip.
//! A visit counts when the page's script runs, so a scanner that fetches the link is not
//! a visit.
//!
//! The words are tagged when they are written, before anyone approves them, so what is
//! approved is what is sent (VISION A19). The token says nothing by itself: who it was
//! sent to stays in amux, never in the address.
//!
//! A visit from a person's own link is recorded as "from the link sent to them". It does
//! not sign them in: links get forwarded.

use super::*;
use std::sync::Mutex;

pub const PARAM: &str = "amx";

/// What a link is for.
#[derive(Debug, Clone, Default)]
pub struct Tag {
    pub kind: &'static str,
    pub reff: String,
    pub contact: String,
    pub source: String,
    pub medium: String,
    pub campaign: String,
    pub content: String,
    pub by: String,
}

/// The connected websites, read at most once a minute: this runs while amux's own
/// database is being written.
fn sites() -> Vec<String> {
    static KEPT: Mutex<Option<(i64, Vec<String>)>> = Mutex::new(None);
    let now = now_ms();
    let mut g = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = g.as_ref().filter(|(t, _)| now - t < 60_000) {
        return s.clone();
    }
    let path = crate::config::amux_home().join("analytics.db");
    let read = || -> rusqlite::Result<Vec<String>> {
        shared().read()?.prepare("SELECT json_extract(body,'$.site') FROM projects WHERE json_extract(body,'$.site') IS NOT NULL AND json_extract(body,'$.verified') IS NOT NULL")?
            .query_map([], |r| r.get(0))?.collect()
    };
    let list = if path.exists() { read().unwrap_or_else(|e| {
        tracing::warn!(error = %e, verdict = "analytics_links_sites_unread", measured = false, n_considered = 0, "links went out without tracking: the connected sites could not be read");
        vec![]
    }) } else { vec![] };
    *g = Some((now, list.clone()));
    list
}

/// The address with its token, before any `#`.
fn add(url: &str, token: &str) -> String {
    let (a, hash) = url.split_once('#').map_or((url, None), |(a, h)| (a, Some(h)));
    let sep = if a.contains('?') { if a.ends_with(['?', '&']) { "" } else { "&" } } else { "?" };
    format!("{a}{sep}{PARAM}={token}{}", hash.map(|h| format!("#{h}")).unwrap_or_default())
}

fn new_token(conn: &Connection, url: &str, t: &Tag) -> rusqlite::Result<String> {
    let old: Option<String> = if t.reff.is_empty() { None } else {
        conn.query_row("SELECT token FROM tracked_links WHERE kind=?1 AND ref=?2 AND url=?3", params![t.kind, t.reff, url], |r| r.get(0)).optional()?
    };
    if let Some(k) = old {
        return Ok(k);
    }
    let k = new_id(10);
    conn.execute("INSERT INTO tracked_links(token,url,kind,ref,contact,source,medium,campaign,content,made_by,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![k, url, t.kind, t.reff, t.contact, t.source, t.medium, t.campaign, t.content, t.by, now_ms() / 1000])?;
    Ok(k)
}

/// Where the links to `sites` are in `text`: (start, end). A bare domain in a sentence
/// ("I run example.com") is a name; with a path or https:// it is a link.
fn spots(text: &str, sites: &[String]) -> Vec<(usize, usize)> {
    static RE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| regex::Regex::new(r#"(?i)(https?://)?((?:[a-z0-9-]+\.)+[a-z]{2,})(/[^\s<>"'`\]\[(){}|\\^]*|\?[^\s<>"'`\]\[(){}|\\^]*)?"#).ok());
    let Some(re) = RE.as_ref() else { return vec![] };
    re.captures_iter(text).filter_map(|c| {
        let m = c.get(0)?;
        let end = m.start() + m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '_']).len();
        let u = &text[m.start()..end];
        let joined = text[..m.start()].chars().next_back().is_some_and(|x| x == '@' || x == '/' || x == '.' || x.is_alphanumeric());
        let ours = sites.iter().any(|s| sites::same_site(s, &format!("https://{}", &c[2])));
        (ours && !joined && (c.get(1).is_some() || c.get(3).is_some()) && !u.contains("amx=") && !text[end..].starts_with('@')).then_some((m.start(), end))
    }).collect()
}

fn tag_for(conn: &Connection, text: &str, t: &Tag, sites: &[String]) -> rusqlite::Result<String> {
    let mut out = text.to_string();
    let mut n = 0;
    // From the end, so earlier places stay right.
    for (a, b) in spots(text, sites).into_iter().rev().take(20) {
        let u = &text[a..b];
        let full = if u.contains("://") { u.to_string() } else { format!("https://{u}") };
        let k = new_token(conn, &full, t)?;
        out.replace_range(a..b, &add(u, &k));
        n += 1;
    }
    if n > 0 {
        tracing::info!(kind = t.kind, reff = %t.reff, campaign = %t.campaign, n, verdict = "analytics_links_tagged", measured = true, n_considered = n, "links to our own sites carry where they were sent");
    }
    Ok(out)
}

/// `text` with every link to our own sites tagged. Runs inside the write that stores the
/// text. A failure sends the words as they were: tracking never stops a message.
pub(crate) fn tag(conn: &Connection, text: &str, t: &Tag) -> String {
    if text.is_empty() || !text.contains('.') || crate::config::env_string("AMUX_LINK_TRACKING", "1") == "0" {
        return text.to_string();
    }
    let sites = sites();
    if sites.is_empty() {
        return text.to_string();
    }
    tag_for(conn, text, t, &sites).unwrap_or_else(|e| {
        tracing::warn!(error = %e, reff = %t.reff, verdict = "analytics_links_untagged", measured = false, n_considered = 0, "a message went out without tracked links");
        text.to_string()
    })
}

/// A CRM touch: the channel it goes by, its sequence and step, and who it is to.
pub(crate) fn tag_touch(conn: &Connection, text: &str, touch: &str, contact: &str, (channel, action): (&str, &str), sequence: &str, step: i64) -> String {
    let out = tag(conn, text, &Tag { kind: "touch", reff: touch.into(), contact: contact.into(), source: channel.into(), medium: "outbound".into(),
        campaign: if sequence.is_empty() { "one-off".into() } else { sequence.into() }, content: if step > 0 { format!("step-{step}") } else { String::new() }, by: String::new() });
    // LinkedIn cuts a connection note at 300.
    if action == "connect" && out.chars().count() > 300 { text.to_string() } else { out }
}

/// A person's own copy for a sequence, `{"1": text, ...}`, tagged before the owner reads
/// it: approved copy goes out exactly as approved.
pub(crate) fn tag_copy(conn: &Connection, copy: &str, contact: &str, sequence: &str, channel_of: impl Fn(usize) -> (String, String)) -> String {
    let Ok(Value::Object(mut o)) = serde_json::from_str::<Value>(copy) else { return copy.to_string() };
    for (k, v) in o.iter_mut() {
        if let (Ok(n), Some(t)) = (k.parse::<usize>(), v.as_str()) {
            let (channel, action) = channel_of(n);
            *v = json!(tag_touch(conn, t, &format!("{sequence}/{contact}/{n}"), contact, (&channel, &action), sequence, n as i64));
        }
    }
    Value::Object(o).to_string()
}

/// A social post's caption. The post is found again by the token in its words, so one
/// posted now and one queued for next week join the same way.
pub(crate) async fn tag_post(st: &AppState, caption: &str, platform: &str, account: &str, by: &str) -> String {
    let kept: std::sync::Arc<Mutex<Option<String>>> = Default::default();
    let (k2, text) = (kept.clone(), caption.to_string());
    let t = Tag { kind: "post", reff: format!("post/{platform}/{account}/{}", new_id(8)), source: platform.into(), medium: "social".into(), campaign: format!("{platform} {account}").trim().into(), by: by.into(), ..Default::default() };
    if !caption.contains('.') {
        return caption.to_string();
    }
    let r = st.store.write_async(move |c| {
        *k2.lock().unwrap_or_else(|e| e.into_inner()) = Some(tag(c, &text, &t));
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await;
    if let Err(e) = r {
        tracing::warn!(error = %e, platform, verdict = "analytics_links_untagged", measured = false, n_considered = 0, "a post went out without tracked links");
    }
    let out = kept.lock().unwrap_or_else(|e| e.into_inner()).take();
    out.unwrap_or_else(|| caption.to_string())
}

/// The first tracked link's token in some words.
pub(crate) fn token_in(text: &str) -> Option<&str> {
    let at = text.find("amx=")? + 4;
    let k = &text[at..];
    let k = &k[..k.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(k.len())];
    (!k.is_empty()).then_some(k)
}

/// Visits people made from links sent to them, after `from`: (contact, visit, when, page).
/// For the CRM's timeline.
pub(crate) fn visits(db: &Db, from: i64) -> rusqlite::Result<Vec<(String, String, i64, String)>> {
    db.read()?.prepare("SELECT json_extract(props,'$.\"$contact\"'), session, ts, COALESCE(json_extract(props,'$.\"$host\"'),'') || COALESCE(json_extract(props,'$.\"$pathname\"'),'')
        FROM events WHERE event='$pageview' AND ts>?1 AND json_extract(props,'$.\"$contact\"') IS NOT NULL ORDER BY ts LIMIT 500")?
        .query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect()
}

pub struct Link {
    pub kind: String,
    pub reff: String,
    pub contact: String,
    pub utm: [(&'static str, String); 4],
}
pub fn find(conn: &Connection, token: &str) -> rusqlite::Result<Option<Link>> {
    conn.query_row("SELECT kind,ref,contact,source,medium,campaign,content FROM tracked_links WHERE token=?1", [token], |r| Ok(Link {
        kind: r.get(0)?, reff: r.get(1)?, contact: r.get(2)?,
        utm: [("utm_source", r.get(3)?), ("utm_medium", r.get(4)?), ("utm_campaign", r.get(5)?), ("utm_content", r.get(6)?)],
    })).optional()
}

/// Put what each event's token means on it. The token wins over anything in the page's
/// address, which a visitor can type.
pub fn resolve(conn: &Connection, list: &mut [store::Event]) -> rusqlite::Result<usize> {
    let mut n = 0;
    for p in list.iter_mut().filter_map(|e| e.props.as_object_mut()) {
        // Only amux says who a link was sent to.
        for k in ["$link", "$link_kind", "$link_ref", "$contact"] {
            p.remove(k);
        }
        let Some(k) = p.get(PARAM).and_then(Value::as_str).filter(|k| k.len() <= 40).map(str::to_string) else { continue };
        let Some(l) = find(conn, &k)? else { continue };
        for (name, v) in l.utm {
            if !v.is_empty() {
                p.insert(name.into(), json!(v));
            }
        }
        p.insert("$link".into(), json!(k));
        p.insert("$link_kind".into(), json!(l.kind));
        p.insert("$link_ref".into(), json!(l.reff));
        if !l.contact.is_empty() {
            p.insert("$contact".into(), json!(l.contact));
        }
        n += 1;
    }
    Ok(n)
}

#[derive(Deserialize)]
pub struct Make {
    url: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    medium: String,
    #[serde(default)]
    campaign: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    term: String,
}
/// A link for anywhere amux does not send from itself: an ad, a talk, a partner's page.
/// It carries the UTM names too, so other tools on the page read the same campaign.
pub async fn make(axum::extract::State(st): axum::extract::State<AppState>, h: HeaderMap, Json(m): Json<Make>) -> Res<Json<Value>> {
    let mut u = reqwest::Url::parse(m.url.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https")).ok_or_else(|| No::bad("url", "Enter the whole address, starting with https://."))?;
    if m.source.trim().is_empty() || m.medium.trim().is_empty() {
        return Err(No::bad("source", "Say where the link will be (source) and what kind of place that is (medium)."));
    }
    for (k, v) in [("utm_source", &m.source), ("utm_medium", &m.medium), ("utm_campaign", &m.campaign), ("utm_content", &m.content), ("utm_term", &m.term)] {
        if !v.trim().is_empty() {
            u.query_pairs_mut().append_pair(k, v.trim());
        }
    }
    let t = Tag { kind: "link", source: m.source.trim().into(), medium: m.medium.trim().into(), campaign: m.campaign.trim().into(), content: m.content.trim().into(),
        by: worker(&h).unwrap_or_else(|| "owner".into()), ..Default::default() };
    let kept: std::sync::Arc<Mutex<String>> = Default::default();
    let (k2, url) = (kept.clone(), u.to_string());
    st.store.write_async(move |c| {
        *k2.lock().unwrap_or_else(|e| e.into_inner()) = new_token(c, &url, &t)?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await.map_err(|e| No(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("The link was not kept: {e}")))?;
    let k = kept.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok(Json(json!({"url": add(u.as_str(), &k), "token": k, "channel": channel::channel(&m.source, &m.medium, &m.campaign)})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../../migrations/20261226200000_tracked_links.sql")).unwrap();
        c
    }
    fn t() -> Tag {
        Tag { kind: "touch", reff: "TCH-1".into(), contact: "PPL-1".into(), source: "email".into(), medium: "outbound".into(), campaign: "SEQ-3".into(), content: "step-1".into(), ..Default::default() }
    }

    #[test]
    fn only_links_to_our_sites_are_tagged_and_once() {
        let (c, ours) = (db(), vec!["mixpeek.com".to_string()]);
        let text = "Hi, I run mixpeek.com. See https://mixpeek.com/demo, or docs.mixpeek.com/start?a=1#top. Not https://notmixpeek.com/x or me@mixpeek.com/y or https://acme.io/mixpeek.com/z";
        let out = tag_for(&c, text, &t(), &ours).unwrap();
        assert_eq!(out.matches("amx=").count(), 2, "{out}");
        assert!(out.starts_with("Hi, I run mixpeek.com. See https://mixpeek.com/demo?amx="), "{out}");
        assert!(out.contains("docs.mixpeek.com/start?a=1&amx=") && out.contains("#top. Not https://notmixpeek.com/x or me@mixpeek.com/y or https://acme.io/mixpeek.com/z"), "{out}");
        assert_eq!(tag_for(&c, &out, &t(), &ours).unwrap(), out, "a tagged text stays as it is");
        assert_eq!(tag_for(&c, text, &t(), &ours).unwrap(), out, "the same touch keeps its tokens");
        assert_eq!(token_in(&out).map(str::len), Some(10));
        assert_eq!(token_in("no link"), None);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM tracked_links", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    }

    #[test]
    fn a_token_says_who_and_a_visitor_cannot() {
        let c = db();
        let k = new_token(&c, "https://mixpeek.com/demo", &t()).unwrap();
        let ev = |props: Value| store::Event { uuid: "u".into(), ts: 1, event: "$pageview".into(), person: "p".into(), props };
        let mut l = [ev(json!({"amx": k, "utm_source": "typed"})), ev(json!({"amx": "nope", "$contact": "PPL-9"})), ev(json!({"$contact": "PPL-9"}))];
        assert_eq!(resolve(&c, &mut l).unwrap(), 1);
        assert_eq!((&l[0].props["$contact"], &l[0].props["utm_source"], &l[0].props["utm_campaign"], &l[0].props["$link_ref"]), (&json!("PPL-1"), &json!("email"), &json!("SEQ-3"), &json!("TCH-1")));
        assert!(l[1].props["$contact"].is_null() && l[2].props["$contact"].is_null());
    }
}
