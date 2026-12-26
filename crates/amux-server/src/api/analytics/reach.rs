//! What amux sent, beside what it brought: each sequence and each social post with its
//! sends, replies or impressions, then the people who came from it and what they did.
//!
//! Sends, replies and post numbers are read from amux's own database, where the CRM and
//! Social keep them (A10). Visits and goals are read from analytics. Nothing is copied.

use super::attribution::{by_link, Goal};
use super::query::Range;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

type Came = HashMap<String, (HashSet<String>, HashSet<String>, f64)>;

fn add(v: &mut Value, came: Option<&(HashSet<String>, HashSet<String>, f64)>) {
    v["came"] = json!(came.map_or(0, |c| c.0.len()));
    v["done"] = json!(came.map_or(0, |c| c.1.len()));
    v["value"] = json!(came.map_or(0.0, |c| c.2));
}

/// Sequences (and one-off messages) that sent something in the range.
fn sequences(m: &Connection, came: &Came, steps: &Came, r: &Range) -> rusqlite::Result<Vec<Value>> {
    let (from, to) = (r.from / 1000, r.to / 1000);
    struct Sent { n: i64, who: BTreeMap<String, i64>, channels: HashSet<String>, steps: BTreeMap<i64, (i64, HashSet<String>)> }
    let mut all: BTreeMap<String, Sent> = BTreeMap::new();
    let mut st = m.prepare("SELECT sequence, contact_id, channel, step, done_at FROM crm_touches WHERE status='done' AND deleted IS NULL AND done_at>=?1 AND done_at<?2 LIMIT 100000")?;
    let rows = st.query_map(params![from, to], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)))?;
    for x in rows {
        let (seq, who, channel, step, at) = x?;
        let s = all.entry(if seq.is_empty() { "one-off".into() } else { seq }).or_insert_with(|| Sent { n: 0, who: BTreeMap::new(), channels: HashSet::new(), steps: BTreeMap::new() });
        s.n += 1;
        s.channels.insert(channel);
        let e = s.steps.entry(step).or_default();
        e.0 += 1;
        e.1.insert(who.clone());
        let t = s.who.entry(who).or_insert(at);
        *t = (*t).min(at);
    }
    let mut reply = m.prepare("SELECT EXISTS(SELECT 1 FROM crm_interactions WHERE contact_id=?1 AND direction='in' AND type NOT IN ('event','booking','visit') AND created>=?2)")?;
    let mut book = m.prepare("SELECT EXISTS(SELECT 1 FROM crm_interactions WHERE contact_id=?1 AND type='booking' AND created>=?2)")?;
    let mut out = vec![];
    for (id, s) in all {
        let (mut replied, mut booked) = (0, 0);
        for (who, at) in &s.who {
            replied += reply.query_row(params![who, at], |r| r.get::<_, i64>(0))?;
            booked += book.query_row(params![who, at], |r| r.get::<_, i64>(0))?;
        }
        let name: String = m.query_row("SELECT name FROM crm_sequences WHERE id=?1", [&id], |r| r.get(0)).unwrap_or_else(|_| if id == "one-off" { "One-off messages".into() } else { id.clone() });
        let mut channels: Vec<_> = s.channels.into_iter().collect();
        channels.sort();
        let mut v = json!({"id": id, "name": name, "channels": channels, "sent": s.n, "people": s.who.len(), "replied": replied, "booked": booked,
            "steps": s.steps.iter().map(|(n, (sent, who))| { let mut v = json!({"step": n, "sent": sent, "people": who.len()}); add(&mut v, steps.get(&format!("{id}/step-{n}"))); v }).collect::<Vec<_>>()});
        add(&mut v, came.get(&id));
        out.push(v);
    }
    out.sort_by_key(|v| std::cmp::Reverse(v["sent"].as_i64()));
    Ok(out)
}

/// Social posts in the range, joined to their visits by the link in their words.
fn posts(m: &Connection, came: &Came, r: &Range) -> rusqlite::Result<Vec<Value>> {
    let mut st = m.prepare("SELECT p.id, p.platform, p.account, p.url, p.title, p.caption, p.posted_at,
        (SELECT metrics FROM social_post_metrics x WHERE x.post_row=p.id AND x.measured=1 ORDER BY fetched_at DESC LIMIT 1) FROM social_posts p WHERE p.posted_at>=?1 AND p.posted_at<?2 ORDER BY p.posted_at DESC LIMIT 500")?;
    let rows = st.query_map(params![r.from / 1000, r.to / 1000], |r| {
        let (platform, account, title, caption): (String, String, String, String) = (r.get(1)?, r.get(2)?, r.get(4)?, r.get(5)?);
        let token = super::links::token_in(&caption);
        let metrics: Value = r.get::<_, Option<String>>(7)?.and_then(|m| serde_json::from_str(&m).ok()).unwrap_or(Value::Null);
        let mut v = json!({"id": r.get::<_, i64>(0)?, "platform": platform, "account": account, "url": r.get::<_, String>(3)?, "at": r.get::<_, i64>(6)? * 1000,
            "name": (if title.is_empty() { &caption } else { &title }).chars().take(90).collect::<String>().replace('\n', " "), "metrics": metrics, "tracked": token.is_some()});
        add(&mut v, token.and_then(|t| came.get(t)));
        Ok(v)
    })?;
    rows.collect()
}
pub fn report(main: &Connection, c: &Connection, project: &str, goals: &[Goal], r: &Range) -> rusqlite::Result<Value> {
    let (by_seq, by_step, by_post) = (by_link(c, project, goals, "$campaign", r)?, by_link(c, project, goals, "step", r)?, by_link(c, project, goals, "$link", r)?);
    let (seqs, posts) = (sequences(main, &by_seq, &by_step, r)?, posts(main, &by_post, r)?);
    let n = seqs.len() + posts.len();
    Ok(json!({"sequences": seqs, "posts": posts, "goals": goals.len(), "measured": true, "n_considered": n}))
}
