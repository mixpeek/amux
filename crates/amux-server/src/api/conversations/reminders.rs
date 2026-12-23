//! Messages: mark a post unread, and remind me about a post later.
//!
//! Doron, 2026-12-22: "I want to be able to mark messages unread and also set
//! a reminder that sends a push notification to return to that message."
//!
//! - Mark unread moves the reader's read marker back to just before the post,
//!   so it and everything after it count as unread again, as in Slack.
//! - A reminder is one row per person per post (setting it again moves it).
//!   When it is due, the job below claims it, marks the post unread for that
//!   person, and sends a web push to that person's devices only
//!   (`push::send_to_person`) with a link that opens the post. The iOS app also
//!   schedules it as a local notification when it is set (app.js), because a
//!   suspended iOS app gets no web push.

use super::*;

/// Reminders further out than this are refused: a typo in a year should say so.
const MAX_AHEAD_MS: i64 = 366 * 86_400_000;
/// How often the job looks for due reminders.
const TICK_SECS: u64 = 20;
const JOB: &str = crate::runtime_jobs::registry::ids::CONVERSATION_REMINDERS;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/conversations/{conv}/unread", post(mark_unread))
        .route("/api/conversations/reminders", get(list_reminders))
        .route("/api/conversations/posts/{id}/remind", post(set_reminder).delete(cancel_reminder))
}

/// Move `reader`'s read marker in `conv` back to just before `post_id`. Never
/// forward: a post already unread stays unread from its earlier point.
pub(super) fn unread_from(c: &rusqlite::Connection, reader: &str, conv: &str, post_id: i64) -> rusqlite::Result<usize> {
    c.execute(
        "INSERT INTO conversation_reads (reader, conv, last_id) VALUES (?1,?2,?3) \
         ON CONFLICT(reader, conv) DO UPDATE SET last_id=MIN(last_id, excluded.last_id)",
        rusqlite::params![reader, conv, (post_id - 1).max(0)],
    )
}

/// The reader's pending reminders, soonest first; only `conv` when given.
pub(super) fn pending(c: &rusqlite::Connection, reader: &str, conv: Option<&str>) -> Vec<Value> {
    let Ok(mut st) = c.prepare(
        "SELECT r.id, r.conv, r.post_id, r.due_at, p.author_name, p.body, p.parent_id \
         FROM conversation_reminders r JOIN conversation_posts p ON p.id = r.post_id \
         WHERE r.reader=?1 AND r.fired_at IS NULL AND (?2 IS NULL OR r.conv=?2) AND p.deleted_at IS NULL \
         ORDER BY r.due_at",
    ) else {
        return vec![];
    };
    let mut out = vec![];
    if let Ok(rows) = st.query_map(rusqlite::params![reader, conv], |r| {
        let body: String = r.get(5)?;
        Ok(json!({"id": r.get::<_, i64>(0)?, "conv": r.get::<_, String>(1)?, "post_id": r.get::<_, i64>(2)?,
            "due_at": r.get::<_, i64>(3)?, "author_name": r.get::<_, String>(4)?,
            "snippet": body.chars().take(140).collect::<String>(), "parent_id": r.get::<_, Option<i64>>(6)?}))
    }) {
        out.extend(rows.flatten());
    }
    out
}

async fn mark_unread(State(state): State<AppState>, Path(conv): Path<String>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let lanes = fleet(&state);
    let me = match identify(&headers, &lanes) {
        Ok(w) => w,
        Err(m) => return err(StatusCode::FORBIDDEN, m),
    };
    let Some(conv) = Conv::parse(&conv) else { return err(StatusCode::BAD_REQUEST, "unknown conversation key") };
    if !may_read(&me, &conv, &lanes) {
        return err(StatusCode::FORBIDDEN, "not a conversation you can read");
    }
    let Some(post_id) = b.get("post_id").and_then(Value::as_i64) else {
        return err(StatusCode::BAD_REQUEST, "post_id is required");
    };
    let key = conv.key();
    let in_conv = state.store.read().ok().and_then(|c| author_of(&c, post_id)).is_some_and(|(_, c, _)| c == key);
    if !in_conv {
        return err(StatusCode::NOT_FOUND, "no such post in this conversation");
    }
    let (reader, k2) = (me.key(), key.clone());
    let r = state.store.write_async(move |c| {
        unread_from(c, &reader, &k2, post_id)?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await;
    match r {
        Ok(_) => {
            tracing::info!(conv = %key, post = post_id, by = %me.key(), measured = true, n_considered = 1,
                verdict = "conversation_marked_unread", "Messages: a post was marked unread");
            Json(json!({"ok": true, "conv": key, "last_read": (post_id - 1).max(0)})).into_response()
        }
        Err(e) => err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
}

/// A person and the post they may read, or the refusal to send.
#[allow(clippy::result_large_err)]
fn person_and_post(state: &AppState, headers: &HeaderMap, id: i64) -> Result<(String, String), Response> {
    let lanes = fleet(state);
    let me = identify(headers, &lanes).map_err(|m| err(StatusCode::FORBIDDEN, m))?;
    if !matches!(me, Who::Person { .. }) {
        return Err(err(StatusCode::FORBIDDEN, "reminders are for people; a worker schedules with amux wake"));
    }
    let (_, conv, _) = state.store.read().ok().and_then(|c| author_of(&c, id))
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such post"))?;
    let cv = Conv::parse(&conv).ok_or_else(|| err(StatusCode::NOT_FOUND, "no such post"))?;
    if !may_read(&me, &cv, &lanes) {
        return Err(err(StatusCode::FORBIDDEN, "not a conversation you can read"));
    }
    Ok((me.key(), conv))
}

/// When a reminder asked for at `at` may be set, given `now` (both millis).
pub(super) fn check_due(at: i64, now: i64) -> Result<i64, &'static str> {
    if at < now - 60_000 {
        return Err("that time has passed");
    }
    if at > now + MAX_AHEAD_MS {
        return Err("a reminder can be at most a year ahead");
    }
    Ok(at.max(now))
}

async fn set_reminder(State(state): State<AppState>, Path(id): Path<i64>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let (reader, conv) = match person_and_post(&state, &headers, id) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let Some(at) = b.get("at").and_then(Value::as_i64) else { return err(StatusCode::BAD_REQUEST, "at (unix millis) is required") };
    let now = now_ms();
    let due = match check_due(at, now) {
        Ok(d) => d,
        Err(m) => return err(StatusCode::BAD_REQUEST, m),
    };
    let (r2, c2) = (reader.clone(), conv.clone());
    let w = state.store.write_async(move |c| {
        c.execute(
            "INSERT INTO conversation_reminders (reader, conv, post_id, due_at, created_at) VALUES (?1,?2,?3,?4,?5) \
             ON CONFLICT(reader, post_id) DO UPDATE SET due_at=excluded.due_at, created_at=excluded.created_at, fired_at=NULL, devices=NULL",
            rusqlite::params![r2, c2, id, due, now],
        )?;
        collab::save_post(c, &r2, id)?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await;
    if let Err(e) = w {
        return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
    }
    tracing::info!(conv = %conv, post = id, by = %reader, in_min = (due - now) / 60_000, measured = true, n_considered = 1,
        verdict = "conversation_reminder_set", "Messages: a reminder was set on a post");
    let mine = state.store.read().map(|c| pending(&c, &reader, Some(conv.as_str()))).unwrap_or_default();
    Json(json!({"ok": true, "post_id": id, "due_at": due, "reminders": mine})).into_response()
}

async fn cancel_reminder(State(state): State<AppState>, Path(id): Path<i64>, headers: HeaderMap) -> Response {
    let (reader, conv) = match person_and_post(&state, &headers, id) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let r2 = reader.clone();
    let cell = Arc::new(Mutex::new(0usize));
    let n = cell.clone();
    let w = state.store.write_async(move |c| {
        let k = c.execute("DELETE FROM conversation_reminders WHERE reader=?1 AND post_id=?2 AND fired_at IS NULL",
            rusqlite::params![r2, id])?;
        *n.lock().unwrap_or_else(|p| p.into_inner()) = k;
        Ok(crate::db::WriteOutcome { applied: k > 0, events: vec![] })
    }).await;
    if let Err(e) = w {
        return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
    }
    let removed = *cell.lock().unwrap_or_else(|p| p.into_inner());
    tracing::info!(conv = %conv, post = id, by = %reader, removed, measured = true, n_considered = 1,
        verdict = "conversation_reminder_cancelled", "Messages: a reminder was cancelled");
    let mine = state.store.read().map(|c| pending(&c, &reader, Some(conv.as_str()))).unwrap_or_default();
    Json(json!({"ok": true, "post_id": id, "removed": removed, "reminders": mine})).into_response()
}

async fn list_reminders(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let lanes = fleet(&state);
    let me = match identify(&headers, &lanes) {
        Ok(w) => w,
        Err(m) => return err(StatusCode::FORBIDDEN, m),
    };
    let rows = state.store.read().map(|c| pending(&c, &me.key(), None)).unwrap_or_default();
    Json(json!({"measured": true, "n_considered": rows.len(), "reminders": rows})).into_response()
}

/// One due reminder, claimed by the job.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Due {
    pub id: i64,
    pub reader: String,
    pub conv: String,
    pub post_id: i64,
    /// None when the post was deleted since: nothing to return to.
    pub post: Option<(String, String, Option<i64>)>,
}

/// Claim every reminder due by `now` (so two ticks cannot both send one) and
/// mark each post unread for its reader. Returns what was claimed.
pub(super) fn claim_due(c: &rusqlite::Connection, now: i64) -> rusqlite::Result<Vec<Due>> {
    let mut st = c.prepare(
        "UPDATE conversation_reminders SET fired_at=?1 WHERE fired_at IS NULL AND due_at<=?1 \
         RETURNING id, reader, conv, post_id",
    )?;
    let claimed: Vec<(i64, String, String, i64)> = st
        .query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    drop(st);
    let mut out = Vec::with_capacity(claimed.len());
    for (id, reader, conv, post_id) in claimed {
        let post = c.query_row(
            "SELECT author_name, body, parent_id FROM conversation_posts WHERE id=?1 AND deleted_at IS NULL",
            [post_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).ok();
        if post.is_some() {
            unread_from(c, &reader, &conv, post_id)?;
        }
        out.push(Due { id, reader, conv, post_id, post });
    }
    Ok(out)
}

/// The push for a due reminder: title, body and the link that opens the post.
pub(super) fn reminder_push(d: &Due, place: &str) -> Option<(String, String, String)> {
    let (author, body, parent) = d.post.as_ref()?;
    let snippet: String = body.chars().take(180).collect();
    let url = format!("/#messages={}&post={}", d.conv, parent.unwrap_or(d.post_id));
    Some((format!("Reminder: {author} in {place}"), snippet, url))
}

fn place_of(conv: &str) -> String {
    match Conv::parse(conv) {
        Some(Conv::Group(g)) => format!("#{g}"),
        Some(Conv::Worker(w)) => w,
        Some(Conv::Direct(w, _)) => format!("a direct message with {w}"),
        Some(Conv::Room(_)) => "a group message".into(),
        Some(Conv::Pair(a, b)) => format!("{a} and {b}'s direct message"),
        _ => "a direct message".into(),
    }
}

/// One pass: claim what is due, then push each to its reader's devices.
pub(crate) async fn tick(state: &AppState) -> usize {
    let cell: Arc<Mutex<Vec<Due>>> = Arc::new(Mutex::new(vec![]));
    let out = cell.clone();
    let now = now_ms();
    let w = state.store.write_async(move |c| {
        let due = claim_due(c, now)?;
        let events = due.iter().filter(|d| d.post.is_some())
            .map(|d| post_event(&d.conv, d.post_id, d.post.as_ref().and_then(|p| p.2), "reminder")).collect();
        let applied = !due.is_empty();
        *out.lock().unwrap_or_else(|p| p.into_inner()) = due;
        Ok(crate::db::WriteOutcome { applied, events })
    }).await;
    if let Err(e) = w {
        tracing::warn!(error = %e, measured = false, verdict = "conversation_reminders_unclaimed",
            "Messages: due reminders could not be claimed; the next tick tries again");
        return 0;
    }
    let due = std::mem::take(&mut *cell.lock().unwrap_or_else(|p| p.into_inner()));
    for d in &due {
        let Some((title, body, url)) = reminder_push(d, &place_of(&d.conv)) else {
            tracing::info!(reminder = d.id, post = d.post_id, measured = true, n_considered = 1,
                verdict = "conversation_reminder_post_gone", "Messages: a reminder came due for a deleted post; nothing sent");
            continue;
        };
        let sent = crate::push::send_to_person(state, &d.reader, &title, &body, &format!("remind-{}", d.id), &url).await;
        let reached = sent.iter().filter(|r| r["status"].as_u64().is_some_and(|s| (200..300).contains(&s))).count();
        let (id, n) = (d.id, reached as i64);
        if let Err(e) = state.store.write_async(move |c| {
            c.execute("UPDATE conversation_reminders SET devices=?1 WHERE id=?2", rusqlite::params![n, id])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await {
            tracing::warn!(reminder = d.id, error = %e, measured = true, n_considered = 1, verdict = "conversation_reminder_devices_unwritten",
                "Messages: a reminder was pushed but its device count was not stored");
        }
        if reached == 0 {
            // Still marked unread, and an open page or the iOS app shows it;
            // but no device of theirs got a push, so say so where it is looked for.
            tracing::warn!(reminder = d.id, reader = %d.reader, conv = %d.conv, post = d.post_id, devices = sent.len(),
                measured = true, n_considered = 1, verdict = "conversation_reminder_no_device",
                "Messages: a reminder came due and reached no push device of its person");
        } else {
            tracing::info!(reminder = d.id, reader = %d.reader, conv = %d.conv, post = d.post_id, devices = reached,
                measured = true, n_considered = 1, verdict = "conversation_reminder_fired",
                "Messages: a reminder came due and was pushed");
        }
    }
    due.len()
}

pub(crate) fn spawn(state: AppState) -> crate::runtime_jobs::PeriodicTask {
    crate::runtime_jobs::spawn_periodic(JOB, TICK_SECS, move || {
        let st = state.clone();
        async move {
            tick(&st).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE conversation_posts (id INTEGER PRIMARY KEY, conv TEXT, author_key TEXT, author_name TEXT, body TEXT,
                 mentions TEXT DEFAULT '[]', parent_id INTEGER, ts INTEGER, deleted_at INTEGER);
             CREATE TABLE conversation_reads (reader TEXT, conv TEXT, last_id INTEGER, PRIMARY KEY (reader, conv));",
        ).unwrap();
        c.execute_batch(include_str!("../../../migrations/0210_conversation_reminders.sql")
            .lines().filter(|l| !l.starts_with("-- ADDCOL")).collect::<Vec<_>>().join("\n").as_str()).unwrap();
        for (id, author, parent) in [(1, "worker:ed", None), (2, "worker:ed", None), (3, "worker:ed", Some(1)), (4, "worker:ed", None)] {
            c.execute("INSERT INTO conversation_posts (id, conv, author_key, author_name, body, parent_id, ts) VALUES (?1,'g:ops',?2,'ed',?3,?4,?1)",
                rusqlite::params![id, author, format!("post {id}"), parent]).unwrap();
        }
        c
    }

    const ME: &str = "person:doron@x.com";

    #[test]
    fn marking_a_post_unread_counts_it_and_what_follows_and_never_moves_the_marker_forward() {
        let c = db();
        c.execute("INSERT INTO conversation_reads VALUES (?1,'g:ops',4)", [ME]).unwrap();
        assert_eq!(counts(&c, ME)["g:ops"].0, 0, "all read");
        unread_from(&c, ME, "g:ops", 2).unwrap();
        assert_eq!(counts(&c, ME)["g:ops"].0, 3, "post 2 and the 2 after it are unread again");
        unread_from(&c, ME, "g:ops", 4).unwrap();
        assert_eq!(counts(&c, ME)["g:ops"].0, 3, "a later mark does not hide the earlier one");
        assert_eq!(counts(&c, "person:owner")["g:ops"].0, 4, "another reader is untouched");
    }

    #[test]
    fn a_due_reminder_is_claimed_once_marks_its_post_unread_and_links_to_it() {
        let c = db();
        c.execute("INSERT INTO conversation_reads VALUES (?1,'g:ops',4)", [ME]).unwrap();
        let add = |post: i64, due: i64| c.execute(
            "INSERT INTO conversation_reminders (reader, conv, post_id, due_at, created_at) VALUES (?1,'g:ops',?2,?3,0)",
            rusqlite::params![ME, post, due]).unwrap();
        add(3, 1_000);   // a thread reply
        add(4, 9_000);   // not due yet
        assert_eq!(pending(&c, ME, None).len(), 2);
        let due = claim_due(&c, 5_000).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!((due[0].post_id, due[0].reader.as_str()), (3, ME));
        assert!(claim_due(&c, 5_000).unwrap().is_empty(), "claimed once, never sent twice");
        assert_eq!(counts(&c, ME)["g:ops"].0, 2, "the reminded post is unread again");
        let (title, body, url) = reminder_push(&due[0], "#ops").unwrap();
        assert_eq!(title, "Reminder: ed in #ops");
        assert_eq!(body, "post 3");
        assert_eq!(url, "/#messages=g:ops&post=1", "a reply opens its thread");
        assert_eq!(pending(&c, ME, None).iter().map(|r| r["post_id"].as_i64().unwrap()).collect::<Vec<_>>(), vec![4]);
    }

    #[test]
    fn a_reminder_on_a_deleted_post_is_claimed_and_sends_nothing() {
        let c = db();
        c.execute("INSERT INTO conversation_reminders (reader, conv, post_id, due_at, created_at) VALUES (?1,'g:ops',2,1,0)", [ME]).unwrap();
        c.execute("UPDATE conversation_posts SET deleted_at=1 WHERE id=2", []).unwrap();
        let due = claim_due(&c, 10).unwrap();
        assert_eq!(due.len(), 1);
        assert!(reminder_push(&due[0], "#ops").is_none());
        assert!(counts(&c, ME).get("g:ops").is_none_or(|x| x.0 == 4), "nothing marked for a post that is gone");
    }

    #[test]
    fn a_reminder_time_must_be_ahead_and_within_a_year() {
        let now = 1_000_000_000;
        assert_eq!(check_due(now + 60_000, now), Ok(now + 60_000));
        assert_eq!(check_due(now - 30_000, now), Ok(now), "a few seconds late is now");
        assert!(check_due(now - 120_000, now).is_err());
        assert!(check_due(now + MAX_AHEAD_MS + 1, now).is_err());
    }

    #[test]
    fn a_reminder_reaches_only_its_persons_devices_and_unknown_ones_count_as_the_owners() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE push_subscriptions (endpoint TEXT PRIMARY KEY, p256dh TEXT, auth TEXT, ua TEXT, created INTEGER, person TEXT);
            INSERT INTO push_subscriptions VALUES ('e-doron','k','a','',0,'person:doron@x.com'), ('e-ethan','k','a','',0,'person:ethan@x.com'),
                                                  ('e-old','k','a','',0,NULL), ('e-owner','k','a','',0,'person:owner');").unwrap();
        let ends = |p: Option<&str>| -> Vec<String> {
            let mut st = c.prepare(crate::push::subscriptions_sql(p)).unwrap();
            let mut v: Vec<String> = st.query_map([p], |r| r.get(0)).unwrap().flatten().collect();
            v.sort();
            v
        };
        assert_eq!(ends(Some("person:doron@x.com")), vec!["e-doron"]);
        assert_eq!(ends(Some("person:owner")), vec!["e-old", "e-owner"]);
        assert_eq!(ends(None).len(), 4, "send_all still reaches every device");
    }
}
