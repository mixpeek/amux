//! Messages as the team's chat (owner, 2026-12-23, MSG-164268: "it should be
//! like Slack, an amux version of Slack"): the parts around a post.
//!
//! - Threads: the threads you follow, unread first (`GET .../threads`).
//! - Activity: mentions, replies in your threads, reactions to your posts.
//! - Later: saved posts, and notes with a reminder. A post's reminder is
//!   `reminders.rs`; setting one also saves the post here.
//! - Drafts, and posts scheduled for a time (`run_due`, every few seconds).
//! - Your settings per conversation: star, mute, leave, notifications, section.
//! - A channel's topic, a person's status and do-not-disturb.
//! - `@here`, `@channel`, `@everyone`, `@workers`, and named groups.
//! - Forwarding a post into another conversation.
//!
//! Every route checks `may_read` for the conversation it touches, as the
//! routes in the parent module do. What was read from Slack and what was built
//! or left out is in docs/design/messages-team-chat.md.

use super::*;

/// Most workers one `@workers` (or group) post may wake: each is a full turn.
const MAX_FANOUT: usize = 20;
/// Most members of one group message, the poster included.
pub(super) const MAX_ROOM: usize = 9;
const MAX_NOTE: usize = 2000;
pub(super) const SPECIAL: [&str; 4] = ["here", "channel", "everyone", "workers"];

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/conversations/threads", get(threads))
        .route("/api/conversations/threads/{root}", post(set_thread))
        .route("/api/conversations/activity", get(activity).post(activity_read))
        .route("/api/conversations/saved", get(saved).post(save))
        .route("/api/conversations/saved/{id}", axum::routing::patch(patch_saved).delete(delete_saved))
        .route("/api/conversations/drafts", get(drafts))
        .route("/api/conversations/scheduled/{id}", axum::routing::patch(patch_scheduled).delete(cancel_scheduled))
        .route("/api/conversations/status", axum::routing::put(set_status))
        .route("/api/conversations/usergroups", get(usergroups).post(set_usergroup))
        .route("/api/conversations/usergroups/{handle}", axum::routing::delete(delete_usergroup))
        .route("/api/conversations/{conv}/draft", axum::routing::put(set_draft))
        .route("/api/conversations/{conv}/schedule", post(schedule))
        .route("/api/conversations/{conv}/prefs", axum::routing::patch(set_prefs))
        .route("/api/conversations/{conv}/topic", axum::routing::put(set_topic))
        .route("/api/conversations/{conv}/files", get(files))
}

type Fail = Box<Response>;

fn fail(code: StatusCode, msg: impl Into<String>) -> Fail {
    Box::new(err(code, msg))
}

/// Who is asking, and the fleet their access is judged against.
fn caller(state: &AppState, headers: &HeaderMap) -> Result<(Who, Fleet), Fail> {
    let f = fleet(state);
    let me = identify(headers, &f).map_err(|m| fail(StatusCode::FORBIDDEN, m))?;
    Ok((me, f))
}

/// The same, for what only a person has (drafts, Later, status, settings).
fn person(state: &AppState, headers: &HeaderMap) -> Result<(Who, Fleet), Fail> {
    let (me, f) = caller(state, headers)?;
    match me {
        Who::Person { .. } => Ok((me, f)),
        Who::Worker { name, .. } | Who::IsolatedWorker { name } => Err(fail(StatusCode::FORBIDDEN,
            format!("this belongs to a person; worker:{name} has no drafts, saved posts, status or settings (to act later, use amux wake)"))),
    }
}

fn readable(me: &Who, f: &Fleet, conv: &str) -> Result<Conv, Fail> {
    let c = Conv::parse(conv).ok_or_else(|| fail(StatusCode::BAD_REQUEST, "unknown conversation key"))?;
    if !may_read(me, &c, f) {
        return Err(fail(StatusCode::FORBIDDEN, "not a conversation you can read"));
    }
    Ok(c)
}

fn conn_of(state: &AppState) -> Result<impl std::ops::Deref<Target = rusqlite::Connection>, Fail> {
    state.store.read().map_err(|_| fail(StatusCode::SERVICE_UNAVAILABLE, "store unavailable"))
}

/// One write with no post in it. `applied` is false when nothing matched.
async fn write<F>(state: &AppState, events: Vec<crate::db::PendingEvent>, f: F) -> Result<usize, Fail>
where
    F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<usize> + Send + 'static,
{
    let n = Arc::new(Mutex::new(0usize));
    let n2 = n.clone();
    state.store.write_async(move |c| {
        let k = f(c)?;
        if let Ok(mut g) = n2.lock() { *g = k; }
        Ok(crate::db::WriteOutcome { applied: k > 0, events: if k > 0 { events } else { vec![] } })
    }).await.map_err(|e| fail(StatusCode::SERVICE_UNAVAILABLE, format!("could not store it: {e}")))?;
    let k = n.lock().map(|g| *g).unwrap_or(0);
    Ok(k)
}

fn answer(r: Result<Value, Fail>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => *e,
    }
}

fn post_by_id(c: &rusqlite::Connection, id: i64) -> Option<Value> {
    c.query_row(&format!("SELECT {POST_COLS} FROM conversation_posts WHERE id=?1"), [id], post_row).ok()
}

fn visible(me: &Who, f: &Fleet, p: &Value) -> bool {
    p["conv"].as_str().and_then(Conv::parse).is_some_and(|c| may_read(me, &c, f))
}

fn marker(c: &rusqlite::Connection, reader: &str, key: &str) -> Option<i64> {
    c.query_row("SELECT last_id FROM conversation_reads WHERE reader=?1 AND conv=?2", rusqlite::params![reader, key], |r| r.get(0)).ok()
}

// ---- threads ---------------------------------------------------------------------

struct ThreadRow {
    root: i64,
    replies: i64,
    unread: i64,
}

/// The threads a reader follows, latest reply first: ones they wrote in or
/// were mentioned in, plus ones followed by hand, minus ones unfollowed. An
/// outcome's thread (`o:`) is followed on Home, not here.
fn thread_rows(c: &rusqlite::Connection, me: &str) -> rusqlite::Result<Vec<ThreadRow>> {
    let base = marker(c, "*", "t:baseline").unwrap_or(0);
    let mut q = c.prepare(
        "WITH mine(root) AS (
             SELECT COALESCE(parent_id, id) FROM conversation_posts WHERE author_key=?1 AND deleted_at IS NULL
             UNION SELECT COALESCE(parent_id, id) FROM conversation_posts WHERE mentions LIKE ?2
             UNION SELECT root FROM conversation_follows WHERE reader=?1 AND following=1
             EXCEPT SELECT root FROM conversation_follows WHERE reader=?1 AND following=0),
         seen(root, upto) AS (
             SELECT m.root, MAX(?3, COALESCE(r.last_id, 0),
                 COALESCE((SELECT MAX(id) FROM conversation_posts x WHERE x.parent_id=m.root AND x.author_key=?1), 0))
             FROM mine m LEFT JOIN conversation_reads r ON r.reader=?1 AND r.conv='t:' || m.root)
         SELECT p.parent_id, COUNT(*), SUM(p.id > s.upto AND p.author_key<>?1), MAX(p.id)
         FROM seen s JOIN conversation_posts p ON p.parent_id=s.root
         WHERE p.deleted_at IS NULL AND p.conv NOT LIKE 'o:%' GROUP BY p.parent_id ORDER BY 4 DESC LIMIT 200")?;
    let rows = q.query_map(rusqlite::params![me, format!("%\"{me}\"%"), base], |r| {
        Ok(ThreadRow { root: r.get(0)?, replies: r.get(1)?, unread: r.get(2)? })
    })?;
    rows.collect()
}

async fn threads(State(state): State<AppState>, headers: HeaderMap, RawQuery(raw): RawQuery) -> Response {
    answer((|| {
        let (me, f) = caller(&state, &headers)?;
        let c = conn_of(&state)?;
        let limit: usize = qs(&raw).get("limit").and_then(|v| v.parse().ok()).unwrap_or(30).clamp(1, 100);
        let rows = thread_rows(&c, &me.key()).map_err(|e| fail(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        let n = rows.len();
        let mut out = Vec::new();
        for t in rows {
            let Some(root) = post_by_id(&c, t.root).filter(|p| visible(&me, &f, p)) else { continue };
            let mut last: Vec<Value> = c.prepare(&format!(
                "SELECT {POST_COLS} FROM conversation_posts WHERE parent_id=?1 AND deleted_at IS NULL ORDER BY id DESC LIMIT 3"))
                .and_then(|mut q| q.query_map([t.root], post_row)?.collect()).unwrap_or_default();
            last.reverse();
            out.push(json!({"root": root, "replies": last, "reply_count": t.replies, "unread": t.unread}));
            if out.len() >= limit { break; }
        }
        // Unread first, each part still latest first.
        out.sort_by_key(|t| t["unread"].as_i64().unwrap_or(0) == 0);
        Ok(json!({"threads": out, "measured": true, "n_considered": n}))
    })())
}

/// `{"read": true}` marks a thread read; `{"following": bool}` follows or not.
async fn set_thread(State(state): State<AppState>, Path(root): Path<i64>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, f) = caller(&state, &headers)?;
        let conv = conn_of(&state)?.query_row("SELECT conv FROM conversation_posts WHERE id=?1 AND parent_id IS NULL", [root], |r| r.get::<_, String>(0))
            .map_err(|_| fail(StatusCode::NOT_FOUND, "no such thread"))?;
        readable(&me, &f, &conv)?;
        let key = me.key();
        let (read, following) = (b["read"].as_bool().unwrap_or(false), b["following"].as_bool());
        write(&state, vec![], move |c| {
            if read {
                c.execute("INSERT INTO conversation_reads (reader, conv, last_id) \
                           SELECT ?1, 't:' || ?2, MAX(id) FROM conversation_posts WHERE id=?2 OR parent_id=?2 \
                           ON CONFLICT(reader, conv) DO UPDATE SET last_id=MAX(last_id, excluded.last_id)", rusqlite::params![key, root])?;
            }
            if let Some(on) = following {
                c.execute("INSERT INTO conversation_follows (reader, root, following) VALUES (?1,?2,?3) \
                           ON CONFLICT(reader, root) DO UPDATE SET following=excluded.following", rusqlite::params![key, root, on as i64])?;
            }
            Ok(1)
        }).await?;
        Ok(json!({"ok": true, "root": root, "following": following}))
    }.await;
    answer(r)
}

/// Whether a reader follows a thread now (the thread pane's button).
pub(super) fn follows(c: &rusqlite::Connection, me: &str, root: i64) -> bool {
    if let Ok(f) = c.query_row("SELECT following FROM conversation_follows WHERE reader=?1 AND root=?2", rusqlite::params![me, root], |r| r.get::<_, i64>(0)) {
        return f != 0;
    }
    c.query_row("SELECT 1 FROM conversation_posts WHERE (id=?1 OR parent_id=?1) AND (author_key=?2 OR mentions LIKE ?3) LIMIT 1",
        rusqlite::params![root, me, format!("%\"{me}\"%")], |_| Ok(())).is_ok()
}

// ---- activity --------------------------------------------------------------------

/// Newest first: `{kind: mention|reply|reaction, ts, post, by, emoji?}`.
fn activity_items(c: &rusqlite::Connection, me: &str, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let cols = POST_COLS.split(", ").map(|c| format!("p.{c}")).collect::<Vec<_>>().join(", ");
    let like = format!("%\"{me}\"%");
    let mut out: Vec<Value> = Vec::new();
    let mut seen: BTreeSet<i64> = BTreeSet::new();
    let mut take = |kind: &str, sql: String, args: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<()> {
        let mut q = c.prepare(&sql)?;
        let rows: Vec<Value> = q.query_map(args, post_row)?.collect::<rusqlite::Result<_>>()?;
        for p in rows {
            if seen.insert(p["id"].as_i64().unwrap_or(0)) {
                out.push(json!({"kind": kind, "ts": p["ts"], "by": p["author_name"], "by_key": p["author_key"], "post": p}));
            }
        }
        Ok(())
    };
    take("mention", format!("SELECT {cols} FROM conversation_posts p WHERE p.mentions LIKE ?1 AND p.author_key<>?2 \
        AND p.deleted_at IS NULL AND p.conv NOT LIKE 'o:%' ORDER BY p.id DESC LIMIT ?3"), &[&like, &me, &limit])?;
    let roots: Vec<i64> = thread_rows(c, me)?.iter().take(100).map(|t| t.root).collect();
    let roots = serde_json::to_string(&roots).unwrap_or_else(|_| "[]".into());
    take("reply", format!("SELECT {cols} FROM conversation_posts p WHERE p.parent_id IN (SELECT value FROM json_each(?1)) \
        AND p.author_key<>?2 AND p.deleted_at IS NULL ORDER BY p.id DESC LIMIT ?3"), &[&roots, &me, &limit])?;
    let mut q = c.prepare(&format!("SELECT {cols}, l.emoji, l.by_key, l.ts FROM conversation_reaction_log l \
        JOIN conversation_posts p ON p.id=l.post_id WHERE p.author_key=?1 AND l.by_key<>?1 AND p.deleted_at IS NULL ORDER BY l.ts DESC LIMIT ?2"))?;
    let n = POST_COLS.split(", ").count();
    let reacts: Vec<Value> = q.query_map(rusqlite::params![me, limit], |r| {
        let by: String = r.get(n + 1)?;
        Ok(json!({"kind": "reaction", "post": post_row(r)?, "emoji": r.get::<_, String>(n)?, "ts": r.get::<_, i64>(n + 2)?,
            "by": by.split_once(':').map(|(_, b)| b.split('@').next().unwrap_or(b).to_string()).unwrap_or_default(), "by_key": by}))
    })?.collect::<rusqlite::Result<_>>()?;
    out.extend(reacts);
    out.sort_by_key(|i| std::cmp::Reverse(i["ts"].as_i64().unwrap_or(0)));
    out.truncate(limit as usize);
    Ok(out)
}

fn activity_seen(c: &rusqlite::Connection, me: &str) -> i64 {
    marker(c, me, "a:activity").or_else(|| marker(c, "*", "a:baseline")).unwrap_or(0)
}

async fn activity(State(state): State<AppState>, headers: HeaderMap) -> Response {
    answer((|| {
        let (me, f) = caller(&state, &headers)?;
        let c = conn_of(&state)?;
        let items = activity_items(&c, &me.key(), 150).map_err(|e| fail(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        let n = items.len();
        let items: Vec<Value> = items.into_iter().filter(|i| visible(&me, &f, &i["post"])).collect();
        Ok(json!({"items": items, "seen": activity_seen(&c, &me.key()), "measured": true, "n_considered": n}))
    })())
}

/// Everything shown in Activity up to now has been seen.
async fn activity_read(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let r = async {
        let (me, _) = caller(&state, &headers)?;
        let key = me.key();
        write(&state, vec![], move |c| c.execute("INSERT INTO conversation_reads (reader, conv, last_id) VALUES (?1,'a:activity',?2) \
            ON CONFLICT(reader, conv) DO UPDATE SET last_id=excluded.last_id", rusqlite::params![key, now_ms()])).await?;
        Ok(json!({"ok": true}))
    }.await;
    answer(r)
}

/// Reactions keep a time of their own, in the reaction's transaction.
pub(super) fn log_reaction(c: &rusqlite::Connection, post: i64, emoji: &str, by: &str, on: bool) -> rusqlite::Result<()> {
    if on {
        c.execute("INSERT OR REPLACE INTO conversation_reaction_log (post_id, emoji, by_key, ts) VALUES (?1,?2,?3,?4)", rusqlite::params![post, emoji, by, now_ms()])?;
    } else {
        c.execute("DELETE FROM conversation_reaction_log WHERE post_id=?1 AND emoji=?2 AND by_key=?3", rusqlite::params![post, emoji, by])?;
    }
    Ok(())
}

// ---- later -----------------------------------------------------------------------

async fn saved(State(state): State<AppState>, headers: HeaderMap) -> Response {
    answer((|| {
        let (me, f) = person(&state, &headers)?;
        let c = conn_of(&state)?;
        let rows: Vec<Value> = c.prepare("SELECT s.id, s.post_id, s.note, s.state, COALESCE(s.remind_at, r.due_at), COALESCE(s.reminded_at, r.fired_at), s.created_at \
                FROM conversation_saved s LEFT JOIN conversation_reminders r ON r.reader=s.reader AND r.post_id=s.post_id \
                WHERE s.reader=?1 ORDER BY s.state='done', COALESCE(s.remind_at, r.due_at, s.created_at) DESC LIMIT 300")
            .and_then(|mut q| q.query_map([me.key()], |r| Ok(json!({"id": r.get::<_, i64>(0)?, "post_id": r.get::<_, Option<i64>>(1)?,
                "note": r.get::<_, String>(2)?, "state": r.get::<_, String>(3)?, "remind_at": r.get::<_, Option<i64>>(4)?,
                "reminded_at": r.get::<_, Option<i64>>(5)?, "created_at": r.get::<_, i64>(6)?})))?.collect())
            .map_err(|e| fail(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        let n = rows.len();
        let items: Vec<Value> = rows.into_iter().filter_map(|mut s| {
            if let Some(id) = s["post_id"].as_i64() {
                // A post you can no longer read stays saved but is not shown.
                s["post"] = post_by_id(&c, id).filter(|p| visible(&me, &f, p))?;
            }
            Some(s)
        }).collect();
        Ok(json!({"items": items, "measured": true, "n_considered": n}))
    })())
}

fn future(b: &Value, field: &str) -> Result<Option<i64>, Fail> {
    match b.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_i64() {
            // A minute of slack for the time spent choosing it.
            Some(t) if t > now_ms() - 60_000 => Ok(Some(t)),
            Some(_) => Err(fail(StatusCode::BAD_REQUEST, format!("{field} is in the past"))),
            None => Err(fail(StatusCode::BAD_REQUEST, format!("{field} is a time in epoch milliseconds"))),
        },
    }
}

/// `{"post_id": n}`, or `{"note": "...", "remind_at"?: <epoch ms>}`.
async fn save(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, f) = person(&state, &headers)?;
        let note: String = b["note"].as_str().unwrap_or("").trim().chars().take(MAX_NOTE).collect();
        let post = b["post_id"].as_i64();
        if let Some(id) = post {
            conn_of(&state)?.query_row("SELECT conv FROM conversation_posts WHERE id=?1 AND deleted_at IS NULL", [id], |r| r.get::<_, String>(0))
                .map_err(|_| fail(StatusCode::NOT_FOUND, "no such post")).and_then(|c| readable(&me, &f, &c))?;
        } else if note.is_empty() {
            return Err(fail(StatusCode::BAD_REQUEST, "send post_id or note"));
        }
        let at = future(&b, "remind_at")?;
        if post.is_some() && at.is_some() {
            return Err(fail(StatusCode::BAD_REQUEST, "a post's reminder is POST /api/conversations/posts/{id}/remind"));
        }
        let key = me.key();
        write(&state, vec![], move |c| match post {
            Some(id) => save_post(c, &key, id),
            None => c.execute("INSERT INTO conversation_saved (reader, note, remind_at, created_at) VALUES (?1,?2,?3,?4)", rusqlite::params![key, note, at, now_ms()]),
        }).await?;
        Ok(json!({"ok": true, "remind_at": at}))
    }.await;
    answer(r)
}

/// Put a post in a reader's Later list, or back in it.
pub(super) fn save_post(c: &rusqlite::Connection, reader: &str, post: i64) -> rusqlite::Result<usize> {
    c.execute("INSERT INTO conversation_saved (reader, post_id, created_at) VALUES (?1,?2,?3) \
        ON CONFLICT(reader, post_id) WHERE post_id IS NOT NULL DO UPDATE SET state='open'", rusqlite::params![reader, post, now_ms()])
}

/// A saved post that is done or removed needs no reminder any more.
fn drop_reminder(c: &rusqlite::Connection, reader: &str, saved: i64) -> rusqlite::Result<usize> {
    c.execute("DELETE FROM conversation_reminders WHERE reader=?1 AND post_id=(SELECT post_id FROM conversation_saved WHERE id=?2 AND reader=?1)",
        rusqlite::params![reader, saved])
}

async fn patch_saved(State(state): State<AppState>, Path(id): Path<i64>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, _) = person(&state, &headers)?;
        let st = b["state"].as_str().map(str::to_string);
        if st.as_deref().is_some_and(|s| s != "open" && s != "done") {
            return Err(fail(StatusCode::BAD_REQUEST, "state is open or done"));
        }
        let (at, set_at, key) = (future(&b, "remind_at")?, b.get("remind_at").is_some(), me.key());
        let n = write(&state, vec![], move |c| {
            if st.as_deref() == Some("done") { drop_reminder(c, &key, id)?; }
            // Only a note keeps its time here.
            c.execute("UPDATE conversation_saved SET state=COALESCE(?3, state), remind_at=CASE WHEN ?4 AND post_id IS NULL THEN ?5 ELSE remind_at END, \
                reminded_at=CASE WHEN ?4 THEN NULL ELSE reminded_at END WHERE id=?1 AND reader=?2", rusqlite::params![id, key, st, set_at, at])
        }).await?;
        if n == 0 { return Err(fail(StatusCode::NOT_FOUND, "not in your Later list")); }
        Ok(json!({"ok": true, "id": id}))
    }.await;
    answer(r)
}

async fn delete_saved(State(state): State<AppState>, Path(id): Path<i64>, headers: HeaderMap) -> Response {
    let r = async {
        let (me, _) = person(&state, &headers)?;
        let key = me.key();
        let n = write(&state, vec![], move |c| {
            drop_reminder(c, &key, id)?;
            c.execute("DELETE FROM conversation_saved WHERE id=?1 AND reader=?2", rusqlite::params![id, key])
        }).await?;
        if n == 0 { return Err(fail(StatusCode::NOT_FOUND, "not in your Later list")); }
        Ok(json!({"ok": true, "id": id}))
    }.await;
    answer(r)
}

// ---- drafts, scheduled, sent -------------------------------------------------------

/// `{"body": "...", "root": <thread>|0}`; an empty body clears the draft.
async fn set_draft(State(state): State<AppState>, Path(conv): Path<String>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, f) = person(&state, &headers)?;
        let conv = readable(&me, &f, &conv)?.key();
        let body: String = b["body"].as_str().unwrap_or("").chars().take(MAX_BODY).collect();
        let (root, key) = (b["root"].as_i64().unwrap_or(0), me.key());
        write(&state, vec![], move |c| if body.trim().is_empty() {
            c.execute("DELETE FROM conversation_drafts WHERE reader=?1 AND conv=?2 AND root=?3", rusqlite::params![key, conv, root])
        } else {
            c.execute("INSERT INTO conversation_drafts (reader, conv, root, body, updated_at) VALUES (?1,?2,?3,?4,?5) \
                ON CONFLICT(reader, conv, root) DO UPDATE SET body=excluded.body, updated_at=excluded.updated_at", rusqlite::params![key, conv, root, body, now_ms()])
        }).await?;
        Ok(json!({"ok": true}))
    }.await;
    answer(r)
}

async fn drafts(State(state): State<AppState>, headers: HeaderMap) -> Response {
    answer((|| {
        let (me, f) = person(&state, &headers)?;
        let c = conn_of(&state)?;
        let key = me.key();
        let bad = |e: rusqlite::Error| fail(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
        let drafts: Vec<Value> = c.prepare("SELECT conv, root, body, updated_at FROM conversation_drafts WHERE reader=?1 ORDER BY updated_at DESC LIMIT 200")
            .and_then(|mut q| q.query_map([&key], |r| Ok(json!({"conv": r.get::<_, String>(0)?, "root": r.get::<_, i64>(1)?,
                "body": r.get::<_, String>(2)?, "ts": r.get::<_, i64>(3)?})))?.collect()).map_err(bad)?;
        let scheduled: Vec<Value> = c.prepare("SELECT id, conv, parent_id, body, send_at, state, error FROM conversation_scheduled \
                WHERE author_key=?1 AND state IN ('pending','failed') ORDER BY send_at LIMIT 200")
            .and_then(|mut q| q.query_map([&key], |r| Ok(json!({"id": r.get::<_, i64>(0)?, "conv": r.get::<_, String>(1)?, "parent_id": r.get::<_, Option<i64>>(2)?,
                "body": r.get::<_, String>(3)?, "send_at": r.get::<_, i64>(4)?, "state": r.get::<_, String>(5)?, "error": r.get::<_, String>(6)?})))?.collect()).map_err(bad)?;
        let sent: Vec<Value> = c.prepare(&format!("SELECT {POST_COLS} FROM conversation_posts WHERE author_key=?1 AND deleted_at IS NULL \
                AND conv NOT LIKE 'o:%' ORDER BY id DESC LIMIT 50"))
            .and_then(|mut q| q.query_map([&key], post_row)?.collect()).map_err(bad)?;
        let sent: Vec<Value> = sent.into_iter().filter(|p| visible(&me, &f, p)).collect();
        Ok(json!({"drafts": drafts, "scheduled": scheduled, "sent": sent, "measured": true, "n_considered": drafts.len() + scheduled.len() + sent.len()}))
    })())
}

/// `{"body", "send_at" (epoch ms), "parent_id"?, "broadcast"?}`.
async fn schedule(State(state): State<AppState>, Path(conv): Path<String>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, f) = person(&state, &headers)?;
        let conv = readable(&me, &f, &conv)?.key();
        let body = b["body"].as_str().unwrap_or("").trim().to_string();
        if body.is_empty() || body.chars().count() > MAX_BODY {
            return Err(fail(StatusCode::BAD_REQUEST, format!("a message needs 1 to {MAX_BODY} characters")));
        }
        let at = future(&b, "send_at")?.ok_or_else(|| fail(StatusCode::BAD_REQUEST, "send_at is required (epoch milliseconds)"))?;
        let (parent, wide, key) = (b["parent_id"].as_i64(), b["broadcast"].as_bool().unwrap_or(false), me.key());
        let gateway = org::local_member_actor(&headers).is_none() && gateway_email(&headers).is_some();
        let k2 = conv.clone();
        write(&state, vec![], move |c| c.execute(
            "INSERT INTO conversation_scheduled (author_key, gateway, conv, parent_id, broadcast, body, send_at, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            rusqlite::params![key, gateway as i64, k2, parent, wide as i64, body, at, now_ms()])).await?;
        tracing::info!(conv = %conv, by = %me.key(), send_at = at, measured = true, n_considered = 1, verdict = "conversation_post_scheduled", "a Messages post was scheduled");
        Ok(json!({"ok": true, "conv": conv, "send_at": at}))
    }.await;
    answer(r)
}

/// A new time or new words for a post that has not gone out; a failed one is tried again.
async fn patch_scheduled(State(state): State<AppState>, Path(id): Path<i64>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, _) = person(&state, &headers)?;
        let at = future(&b, "send_at")?;
        let body = b["body"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && s.chars().count() <= MAX_BODY);
        let key = me.key();
        let n = write(&state, vec![], move |c| c.execute("UPDATE conversation_scheduled SET send_at=COALESCE(?3, send_at), body=COALESCE(?4, body), \
            state='pending', error='' WHERE id=?1 AND author_key=?2 AND state IN ('pending','failed')", rusqlite::params![id, key, at, body])).await?;
        if n == 0 { return Err(fail(StatusCode::NOT_FOUND, "not waiting to be sent")); }
        Ok(json!({"ok": true, "id": id}))
    }.await;
    answer(r)
}

async fn cancel_scheduled(State(state): State<AppState>, Path(id): Path<i64>, headers: HeaderMap) -> Response {
    let r = async {
        let (me, _) = person(&state, &headers)?;
        let key = me.key();
        let n = write(&state, vec![], move |c| c.execute("UPDATE conversation_scheduled SET state='cancelled' WHERE id=?1 AND author_key=?2 \
            AND state IN ('pending','failed')", rusqlite::params![id, key])).await?;
        if n == 0 { return Err(fail(StatusCode::NOT_FOUND, "not waiting to be sent")); }
        Ok(json!({"ok": true, "id": id}))
    }.await;
    answer(r)
}

struct Due {
    id: i64,
    author: String,
    gateway: bool,
    conv: String,
    parent: Option<i64>,
    broadcast: bool,
    body: String,
}

/// Send what is due and give the reminders that are due. Returns (sent,
/// failed, reminded). Access is judged now, not when it was scheduled: someone
/// removed from a channel since then sends nothing there.
pub(crate) async fn run_due(state: &AppState, now: i64) -> (usize, usize, usize) {
    let due: Vec<Due> = state.store.read().ok().and_then(|c| {
        let mut q = c.prepare("SELECT id, author_key, gateway, conv, parent_id, broadcast, body FROM conversation_scheduled \
            WHERE state='pending' AND send_at<=?1 ORDER BY send_at LIMIT 20").ok()?;
        let rows = q.query_map([now], |r| Ok(Due { id: r.get(0)?, author: r.get(1)?, gateway: r.get::<_, i64>(2)? != 0, conv: r.get(3)?,
            parent: r.get(4)?, broadcast: r.get::<_, i64>(5)? != 0, body: r.get(6)? })).ok()?;
        rows.collect::<rusqlite::Result<_>>().ok()
    }).unwrap_or_default();
    let (mut sent, mut failed) = (0, 0);
    for d in due {
        let id = d.id;
        match send_due(state, d).await {
            Ok(()) => sent += 1,
            // The store refused it: still pending, tried again next pass.
            Err((true, why)) => tracing::warn!(scheduled = id, why = %why, measured = true, n_considered = 1,
                verdict = "conversation_scheduled_retry", "a scheduled Messages post could not be stored; it is tried again"),
            Err((false, why)) => {
                failed += 1;
                tracing::warn!(scheduled = id, why = %why, measured = true, n_considered = 1,
                    verdict = "conversation_scheduled_failed", "a scheduled Messages post was not sent; its author sees why in Drafts");
                if write(state, vec![], move |c| c.execute("UPDATE conversation_scheduled SET state='failed', error=?2 WHERE id=?1 AND state='pending'",
                    rusqlite::params![id, why])).await.is_err() {
                    tracing::warn!(scheduled = id, measured = true, n_considered = 1, verdict = "conversation_scheduled_fail_unsaved",
                        "a failed scheduled post could not be marked failed; it stays pending and is tried again");
                }
            }
        }
    }
    (sent, failed, remind_due(state, now).await)
}

async fn send_due(state: &AppState, d: Due) -> Result<(), (bool, String)> {
    let no = |m: &str| (false, m.to_string());
    let f = fleet(state);
    let all = state.store.read().map(|c| people(&c, true)).map_err(|e| (true, e.to_string()))?;
    let email = d.author.strip_prefix("person:").ok_or_else(|| no("not a person"))?.to_string();
    let known = all.iter().find(|p| p.email == email);
    let (scope, name) = match known {
        Some(p) => (p.scope.clone(), p.name.clone()),
        None if d.gateway => (MemberScope::Global, display_for(&email, "")),
        None => return Err(no("you are no longer a member of this workspace")),
    };
    let mut hdrs = HeaderMap::new();
    if d.gateway {
        if let Ok(v) = HeaderValue::from_str(&email) { hdrs.insert("x-amux-user-email", v); }
    } else if email != "owner" {
        org::stamp_member_headers(&mut hdrs, &email, &scope);
    }
    let me = Who::Person { email, scope };
    let conv = Conv::parse(&d.conv).ok_or_else(|| no("unknown conversation"))?;
    if !may_read(&me, &conv, &f) {
        return Err(no("you can no longer post in that conversation"));
    }
    let (row, wide) = (d.id, d.broadcast);
    let also: AlsoWrite = Box::new(move |c, post| {
        mark_broadcast(c, post, wide)?;
        // Zero rows: it was cancelled or sent meanwhile. The error undoes the post.
        match c.execute("UPDATE conversation_scheduled SET state='sent', post_id=?2 WHERE id=?1 AND state='pending'", rusqlite::params![row, post])? {
            0 => Err(rusqlite::Error::QueryReturnedNoRows),
            _ => Ok(()),
        }
    });
    match post_inner(state, conv, &me, me.key(), name, d.body, hdrs, None, d.parent, json!([]), None, Some(also)).await {
        Ok(v) => {
            tracing::info!(scheduled = row, post = %v["id"], measured = true, n_considered = 1, verdict = "conversation_scheduled_sent", "a scheduled Messages post went out");
            Ok(())
        }
        Err(r) => {
            let code = r.status();
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap_or_default();
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            Err((code.is_server_error(), v["error"].as_str().unwrap_or("refused").to_string()))
        }
    }
}

/// Notes in Later whose time has come (a post's reminder is `reminders.rs`).
async fn remind_due(state: &AppState, now: i64) -> usize {
    let due: Vec<(i64, String, String)> = state.store.read().ok().and_then(|c| {
        let mut q = c.prepare("SELECT id, reader, note FROM conversation_saved WHERE post_id IS NULL AND remind_at<=?1 \
            AND reminded_at IS NULL AND state='open' LIMIT 50").ok()?;
        let rows = q.query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()?;
        rows.collect::<rusqlite::Result<_>>().ok()
    }).unwrap_or_default();
    let mut n = 0;
    for (id, reader, note) in due {
        // Every client hears this event, so it names the reader and the row,
        // never the words.
        let ev = crate::db::PendingEvent {
            entity_type: amux_core::revision::EntityType::Other("conversation".into()),
            entity_id: json!({"conv": "@later", "id": id, "op": "note_due", "reader": reader}).to_string(),
            mutation: amux_core::revision::MutationKind::Updated,
            payload: None,
        };
        let done = write(state, vec![ev], move |c| c.execute("UPDATE conversation_saved SET reminded_at=?2 WHERE id=?1 AND reminded_at IS NULL", rusqlite::params![id, now])).await;
        if !matches!(done, Ok(1)) { continue; }
        n += 1;
        let snippet: String = note.chars().take(180).collect();
        let sent = crate::push::send_to_person(state, &reader, "Reminder", &snippet, &format!("later-{id}"), "/#messages=@later").await;
        tracing::info!(saved = id, reader = %reader, devices = sent.len(), measured = true, n_considered = 1,
            verdict = "conversation_note_due", "a Messages note's reminder came due");
    }
    n
}

// ---- settings, topic, status -------------------------------------------------------

/// Any of `starred`, `muted`, `hidden`, `notify`, `section`.
async fn set_prefs(State(state): State<AppState>, Path(conv): Path<String>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, f) = person(&state, &headers)?;
        let conv = readable(&me, &f, &conv)?.key();
        let flag = |k: &str| b[k].as_bool().map(|v| v as i64);
        let notify = b["notify"].as_str().map(str::to_string);
        if notify.as_deref().is_some_and(|n| !["", "all", "mentions", "none"].contains(&n)) {
            return Err(fail(StatusCode::BAD_REQUEST, "notify is '', all, mentions or none"));
        }
        let section: Option<String> = b["section"].as_str().map(|s| s.trim().chars().take(40).collect());
        let (st, mu, hi, key) = (flag("starred"), flag("muted"), flag("hidden"), me.key());
        let k2 = conv.clone();
        write(&state, vec![], move |c| {
            c.execute("INSERT OR IGNORE INTO conversation_prefs (reader, conv, updated_at) VALUES (?1,?2,?3)", rusqlite::params![key, k2, now_ms()])?;
            c.execute("UPDATE conversation_prefs SET starred=COALESCE(?3, starred), muted=COALESCE(?4, muted), hidden=COALESCE(?5, hidden), \
                notify=COALESCE(?6, notify), section=COALESCE(?7, section), updated_at=?8 WHERE reader=?1 AND conv=?2",
                rusqlite::params![key, k2, st, mu, hi, notify, section, now_ms()])
        }).await?;
        let prefs = prefs_of(&*conn_of(&state)?, &me.key()).remove(&conv).unwrap_or(json!({}));
        Ok(json!({"ok": true, "conv": conv, "prefs": prefs}))
    }.await;
    answer(r)
}

fn prefs_of(c: &rusqlite::Connection, reader: &str) -> HashMap<String, Value> {
    c.prepare("SELECT conv, starred, muted, hidden, notify, section FROM conversation_prefs WHERE reader=?1")
        .and_then(|mut q| q.query_map([reader], |r| Ok((r.get::<_, String>(0)?, json!({"starred": r.get::<_, i64>(1)? != 0, "muted": r.get::<_, i64>(2)? != 0,
            "hidden": r.get::<_, i64>(3)? != 0, "notify": r.get::<_, String>(4)?, "section": r.get::<_, String>(5)?}))))?.collect())
        .unwrap_or_default()
}

/// A channel's topic and purpose: any person who reads the channel sets them.
async fn set_topic(State(state): State<AppState>, Path(conv): Path<String>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, f) = person(&state, &headers)?;
        let Conv::Group(g) = readable(&me, &f, &conv)? else { return Err(fail(StatusCode::BAD_REQUEST, "only a channel has a topic")) };
        let text = |k: &str, n: usize| b[k].as_str().map(|s| s.trim().chars().take(n).collect::<String>());
        let (topic, purpose) = (text("topic", 250), text("purpose", 500));
        let (g2, t2, now) = (g.clone(), topic.clone(), chrono::Utc::now().timestamp());
        write(&state, vec![channel_event(&g, "topic")], move |c| {
            c.execute("INSERT OR IGNORE INTO group_config (name, updated) VALUES (?1, ?2)", rusqlite::params![g2, now])?;
            c.execute("UPDATE group_config SET channel_topic=COALESCE(?2, channel_topic), channel_purpose=COALESCE(?3, channel_purpose) WHERE lower(name)=?1",
                rusqlite::params![g2, t2, purpose])
        }).await?;
        tracing::info!(channel = %g, by = %me.key(), measured = true, n_considered = 1, verdict = "conversation_topic_set", "a channel's topic was set");
        Ok(json!({"ok": true, "conv": format!("g:{g}"), "topic": topic}))
    }.await;
    answer(r)
}

/// `{"emoji", "text", "until", "dnd_until"}`: only the fields sent change.
async fn set_status(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let (me, _) = person(&state, &headers)?;
        let key = me.key();
        let text = |k: &str, n: usize| b[k].as_str().map(|s| s.trim().chars().take(n).collect::<String>());
        let (emoji, words) = (text("emoji", 8), text("text", 100));
        let (has_until, until) = (b.get("until").is_some(), b["until"].as_i64());
        let (has_dnd, dnd) = (b.get("dnd_until").is_some(), b["dnd_until"].as_i64());
        write(&state, vec![], move |c| {
            c.execute("INSERT OR IGNORE INTO conversation_status (key, updated_at) VALUES (?1, ?2)", rusqlite::params![key, now_ms()])?;
            c.execute("UPDATE conversation_status SET emoji=COALESCE(?2, emoji), text=COALESCE(?3, text), until=CASE WHEN ?4 THEN ?5 ELSE until END, \
                dnd_until=CASE WHEN ?6 THEN ?7 ELSE dnd_until END, updated_at=?8 WHERE key=?1",
                rusqlite::params![key, emoji, words, has_until, until, has_dnd, dnd, now_ms()])
        }).await?;
        let status = statuses(&*conn_of(&state)?).remove(&me.key()).unwrap_or(Value::Null);
        Ok(json!({"ok": true, "status": status}))
    }.await;
    answer(r)
}

/// Statuses that hold now: one past its time is gone, no sweep needed.
fn statuses(c: &rusqlite::Connection) -> HashMap<String, Value> {
    let now = now_ms();
    c.prepare("SELECT key, emoji, text, until, dnd_until FROM conversation_status")
        .and_then(|mut q| q.query_map([], |r| {
            let live = r.get::<_, Option<i64>>(3)?.is_none_or(|t| t > now);
            let dnd = r.get::<_, Option<i64>>(4)?.filter(|t| *t > now);
            let of = |s: String| if live { s } else { String::new() };
            Ok((r.get::<_, String>(0)?, json!({"emoji": of(r.get(1)?), "text": of(r.get(2)?), "until": r.get::<_, Option<i64>>(3)?.filter(|_| live), "dnd_until": dnd})))
        })?.collect::<rusqlite::Result<HashMap<_, _>>>())
        .unwrap_or_default()
        .into_iter().filter(|(_, v)| v["emoji"] != "" || v["text"] != "" || !v["dnd_until"].is_null()).collect()
}

/// Does this reader want a notification? `addressed` is the default rule's
/// answer (a direct message, a mention, a reply in their thread).
pub(super) fn wants_notification(c: &rusqlite::Connection, reader: &str, conv: &str, addressed: bool, mentioned: bool) -> bool {
    if statuses(c).get(reader).is_some_and(|s| !s["dnd_until"].is_null()) {
        return false;
    }
    let p = prefs_of(c, reader).remove(conv).unwrap_or(json!({}));
    match p["notify"].as_str().unwrap_or("") {
        "none" => false,
        _ if p["muted"] == true => mentioned,
        "all" => true,
        "mentions" => mentioned,
        _ => addressed,
    }
}

// ---- mentions of many --------------------------------------------------------------

fn load_usergroups(c: &rusqlite::Connection) -> Vec<(String, String, Vec<String>)> {
    c.prepare("SELECT handle, title, members FROM conversation_usergroups ORDER BY handle")
        .and_then(|mut q| q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default())))?.collect())
        .unwrap_or_default()
}

/// What `@here`, `@channel`, `@everyone`, `@workers` and named groups in a
/// post stand for: ordinary mention keys, each one somebody who reads this
/// conversation or a worker this poster can reach. A person or worker that has
/// the name keeps it. Only a person may use the four broad ones: a worker that
/// could page everyone would.
pub(super) fn expand_mentions(c: &rusqlite::Connection, me: &Who, body: &str, conv_workers: &[String], reachable: &[String],
    readers: &[Person], already: &[String]) -> Result<Vec<String>, String> {
    let toks = mention_tokens(body);
    if toks.is_empty() {
        return Ok(Vec::new());
    }
    let taken = |t: &str| reachable.iter().any(|w| w.to_lowercase() == t)
        || readers.iter().any(|p| p.name.to_lowercase() == t || p.email.split('@').next() == Some(t));
    let groups = load_usergroups(c);
    let mut out: BTreeSet<String> = BTreeSet::new();
    for t in toks.iter().filter(|t| !taken(t)) {
        if SPECIAL.contains(&t.as_str()) {
            if !matches!(me, Who::Person { .. }) {
                tracing::warn!(worker = %me.key(), token = %t, measured = true, n_considered = 1, verdict = "conversation_broad_mention_refused",
                    "a worker's @here, @channel, @everyone or @workers reaches nobody");
                continue;
            }
            match t.as_str() {
                "workers" => out.extend(conv_workers.iter().filter(|w| reachable.contains(w)).map(|w| format!("worker:{w}"))),
                "here" => out.extend(readers.iter().map(|p| format!("person:{}", p.email)).filter(|k| online(k))),
                _ => out.extend(readers.iter().map(|p| format!("person:{}", p.email))),
            }
        } else if let Some((_, _, members)) = groups.iter().find(|(h, _, _)| h == t) {
            out.extend(members.iter().filter(|m| match m.split_once(':') {
                Some(("worker", w)) => reachable.iter().any(|x| x == w),
                Some(("person", e)) => readers.iter().any(|p| p.email == e),
                _ => false,
            }).cloned());
        }
    }
    out.remove(&me.key());
    for a in already { out.remove(a); }
    let n = out.iter().filter(|k| k.starts_with("worker:")).count();
    if n > MAX_FANOUT {
        return Err(format!("that would start {n} workers at once; name up to {MAX_FANOUT}, or make a group of the ones you need"));
    }
    Ok(out.into_iter().collect())
}

async fn usergroups(State(state): State<AppState>, headers: HeaderMap) -> Response {
    answer((|| {
        caller(&state, &headers)?;
        let gs = load_usergroups(&*conn_of(&state)?);
        Ok(json!({"measured": true, "n_considered": gs.len(),
            "groups": gs.into_iter().map(|(h, t, m)| json!({"handle": h, "title": t, "members": m})).collect::<Vec<_>>()}))
    })())
}

/// `{"handle", "title", "members": ["person:<email>", "worker:<name>"]}`: made
/// or replaced by the owner or an admin.
async fn set_usergroup(State(state): State<AppState>, headers: HeaderMap, Json(b): Json<Value>) -> Response {
    let r = async {
        let f = fleet(&state);
        let by = require_admin(&headers, &f, "usergroup")?;
        let handle = b["handle"].as_str().unwrap_or("").trim().trim_start_matches('@').to_lowercase();
        if !valid_channel_name(&handle) || SPECIAL.contains(&handle.as_str()) {
            return Err(fail(StatusCode::BAD_REQUEST, "a group handle is lowercase letters, digits, - or _, and not here, channel, everyone or workers"));
        }
        let iso = isolated_lanes();
        let all = people(&*conn_of(&state)?, true);
        if f.lanes.iter().chain(iso.iter()).any(|l| l.name.to_lowercase() == handle) || find_person(&all, &handle).is_some() {
            return Err(fail(StatusCode::CONFLICT, format!("@{handle} is already a person or a worker")));
        }
        let members: Vec<String> = serde_json::from_value(b["members"].clone()).unwrap_or_default();
        let unknown: Vec<&String> = members.iter().filter(|m| match m.split_once(':') {
            Some(("worker", w)) => !f.lanes.iter().chain(iso.iter()).any(|l| l.name == w),
            Some(("person", e)) => !all.iter().any(|p| p.email == e),
            _ => true,
        }).collect();
        if members.is_empty() || !unknown.is_empty() {
            return Err(fail(StatusCode::BAD_REQUEST, format!("a group needs members that exist; unknown: {unknown:?}")));
        }
        let title: String = b["title"].as_str().unwrap_or("").trim().chars().take(80).collect();
        let (h2, js, n) = (handle.clone(), json!(members).to_string(), members.len());
        write(&state, vec![], move |c| c.execute("INSERT INTO conversation_usergroups (handle, title, members, created_by, updated_at) VALUES (?1,?2,?3,?4,?5) \
            ON CONFLICT(handle) DO UPDATE SET title=excluded.title, members=excluded.members, updated_at=excluded.updated_at",
            rusqlite::params![h2, title, js, by, now_ms()])).await?;
        Ok(json!({"ok": true, "handle": handle, "members": n}))
    }.await;
    answer(r)
}

async fn delete_usergroup(State(state): State<AppState>, Path(handle): Path<String>, headers: HeaderMap) -> Response {
    let r = async {
        require_admin(&headers, &fleet(&state), "usergroup")?;
        let h = handle.to_lowercase();
        let n = write(&state, vec![], move |c| c.execute("DELETE FROM conversation_usergroups WHERE handle=?1", [h])).await?;
        if n == 0 { return Err(fail(StatusCode::NOT_FOUND, "no such group")); }
        Ok(json!({"ok": true, "handle": handle}))
    }.await;
    answer(r)
}

// ---- posts: forwarded, broadcast, files ----------------------------------------------

pub(super) fn mark_broadcast(c: &rusqlite::Connection, post: i64, wide: bool) -> rusqlite::Result<()> {
    if wide {
        c.execute("UPDATE conversation_posts SET broadcast=1 WHERE id=?1 AND parent_id IS NOT NULL", [post])?;
    }
    Ok(())
}

/// A forwarded post arrives as `{"kind": "post", "id": n}`. The server fills in
/// who wrote it and what it says, from a conversation the forwarder can read,
/// so nobody can put words in another's mouth. Everything else is unchanged.
pub(super) fn resolve_forwards(state: &AppState, me: &Who, f: &Fleet, attachments: Value) -> Result<Value, Fail> {
    let Value::Array(list) = attachments else { return Ok(json!([])) };
    let mut out = Vec::new();
    for a in list {
        if a["kind"] != "post" {
            out.push(a);
            continue;
        }
        let c = conn_of(state)?;
        let p = a["id"].as_i64().and_then(|id| post_by_id(&c, id)).filter(|p| p["deleted"] != true && visible(me, f, p))
            .ok_or_else(|| fail(StatusCode::FORBIDDEN, "that message is not one you can forward"))?;
        out.push(json!({"kind": "post", "id": p["id"], "conv": p["conv"], "parent_id": p["parent_id"], "author_key": p["author_key"],
            "author_name": p["author_name"], "ts": p["ts"], "body": p["body"].as_str().unwrap_or("").chars().take(4000).collect::<String>()}));
    }
    Ok(Value::Array(out))
}

/// The forwarded posts as text, for a worker: it cannot see the card.
pub(super) fn forwarded_text(attachments: &Value) -> String {
    attachments.as_array().into_iter().flatten().filter(|a| a["kind"] == "post").map(|a| format!("\n\nForwarded message from {}:\n{}",
        a["author_name"].as_str().unwrap_or("someone"), a["body"].as_str().unwrap_or(""))).collect()
}

/// Posts here that carry a file, a path or a link, newest first.
async fn files(State(state): State<AppState>, Path(conv): Path<String>, headers: HeaderMap) -> Response {
    answer((|| {
        let (me, f) = caller(&state, &headers)?;
        let conv = readable(&me, &f, &conv)?.key();
        let posts: Vec<Value> = conn_of(&state)?.prepare(&format!("SELECT {POST_COLS} FROM conversation_posts WHERE conv=?1 AND deleted_at IS NULL \
                AND (attachments NOT IN ('','[]') OR body LIKE '%http://%' OR body LIKE '%https://%' OR body LIKE '%@/%' OR body LIKE '%~/%' OR body LIKE '%/Users/%' OR body LIKE '%/home/%') \
                ORDER BY id DESC LIMIT 200"))
            .and_then(|mut q| q.query_map([&conv], post_row)?.collect()).map_err(|e| fail(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        Ok(json!({"posts": posts, "measured": true, "n_considered": posts.len()}))
    })())
}

// ---- group messages and the sidebar -----------------------------------------------

/// `person:a`, `worker:b`, ... sorted and distinct, or None when it is not a
/// group message: three to nine members, at least one a person.
pub(super) fn room_members(rest: &str) -> Option<Vec<String>> {
    let set: BTreeSet<String> = rest.split(',').map(str::trim).filter(|m| !m.is_empty()).map(|m| match m.split_once(':') {
        Some(("person", e)) if !e.trim().is_empty() => Some(format!("person:{}", e.trim().to_ascii_lowercase())),
        Some(("worker", w)) if super::super::session_verbs::valid_session_name(w.trim()) => Some(format!("worker:{}", w.trim())),
        _ => None,
    }).collect::<Option<_>>()?;
    ((3..=MAX_ROOM).contains(&set.len()) && set.iter().any(|m| m.starts_with("person:"))).then(|| set.into_iter().collect())
}

pub(super) fn room_workers(members: &[String]) -> Vec<String> {
    members.iter().filter_map(|m| m.strip_prefix("worker:").map(str::to_string)).collect()
}

/// A new group message names people and workers that exist, and only workers
/// its author can reach. One that already has posts stays open though a member
/// has since left.
pub(super) fn room_refusal(c: &rusqlite::Connection, me: &Who, members: &[String], all: &[Person], lanes: &[Lane]) -> Option<String> {
    let key = format!("m:{}", members.join(","));
    if latest_post_id(c, &key) > 0 {
        return None;
    }
    members.iter().find_map(|m| match m.split_once(':') {
        Some(("person", e)) if !all.iter().any(|p| p.email == e) => Some(format!("no person '{e}' in this workspace")),
        Some(("worker", w)) if !lanes.iter().any(|l| l.name == w) => Some(format!("no worker '{w}' with a Messages thread")),
        Some(("worker", w)) => match me {
            Who::Person { scope, .. } if !person_allows(scope, w, lanes) => Some(format!("you do not have access to worker '{w}'")),
            _ => None,
        },
        _ => None,
    })
}

/// Everything the sidebar needs that `list` did not already have: group
/// messages, each conversation's settings and topic, statuses, and the counts
/// beside Threads, Activity, Later and Drafts. A muted conversation leaves the
/// unread total and keeps its mentions.
pub(super) fn decorate(c: &rusqlite::Connection, me: &Who, f: &Fleet, all: &[Person], v: &mut Value) {
    let key = me.key();
    let stats = counts(c, &key);
    let mut rooms = Vec::new();
    let keys: Vec<String> = c.prepare("SELECT conv FROM conversation_posts WHERE conv LIKE 'm:%' GROUP BY conv ORDER BY MAX(id) DESC")
        .and_then(|mut q| q.query_map([], |r| r.get(0))?.collect()).unwrap_or_default();
    let (mut unread, mut mentions) = (v["totals"]["unread"].as_i64().unwrap_or(0), v["totals"]["mentions"].as_i64().unwrap_or(0));
    for k in keys {
        let Some(conv @ Conv::Room(_)) = Conv::parse(&k) else { continue };
        if !may_read(me, &conv, f) { continue; }
        let Conv::Room(members) = &conv else { continue };
        let (u, m, ts) = stats.get(&k).copied().unwrap_or((0, 0, 0));
        unread += u;
        mentions += m;
        rooms.push(json!({"conv": k, "unread": u, "mentions": m, "last_ts": ts, "members": members.iter().map(|k| {
            let bare = k.split_once(':').map(|(_, b)| b).unwrap_or(k);
            json!({"key": k, "name": all.iter().find(|p| p.email == bare).map(|p| p.name.clone()).unwrap_or_else(|| display_for(bare, "")), "me": *k == key})
        }).collect::<Vec<_>>()}));
    }
    v["rooms"] = json!(rooms);
    let prefs = prefs_of(c, &key);
    let topics: HashMap<String, (String, String)> = c.prepare("SELECT lower(name), channel_topic, channel_purpose FROM group_config WHERE channel_topic<>'' OR channel_purpose<>''")
        .and_then(|mut q| q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?.collect()).unwrap_or_default();
    let status = statuses(c);
    for list in ["channels", "people", "direct", "pairs", "workers", "rooms"] {
        for row in v[list].as_array_mut().into_iter().flatten() {
            if let Some(p) = row["conv"].as_str().and_then(|k| prefs.get(k)) {
                row["prefs"] = p.clone();
                if p["muted"] == true || p["hidden"] == true { unread -= row["unread"].as_i64().unwrap_or(0); }
            }
            if list == "channels" {
                if let Some((t, p)) = row["name"].as_str().and_then(|n| topics.get(n)) {
                    row["topic"] = json!(t);
                    row["purpose"] = json!(p);
                }
            }
            if let Some(s) = row["key"].as_str().and_then(|k| status.get(k)) { row["status"] = s.clone(); }
        }
    }
    v["me"]["status"] = status.get(&key).cloned().unwrap_or(Value::Null);
    v["usergroups"] = json!(load_usergroups(c).into_iter().map(|(h, t, m)| json!({"handle": h, "title": t, "members": m})).collect::<Vec<_>>());
    let one = |sql: &str, now: i64| c.query_row(sql, rusqlite::params![key, now], |r| r.get::<_, i64>(0)).unwrap_or(0);
    let seen = activity_seen(c, &key);
    v["totals"] = json!({"unread": unread, "mentions": mentions,
        "threads": thread_rows(c, &key).map(|t| t.iter().filter(|t| t.unread > 0).count()).unwrap_or(0),
        "reactions": one("SELECT COUNT(*) FROM conversation_reaction_log l JOIN conversation_posts p ON p.id=l.post_id WHERE p.author_key=?1 AND l.by_key<>?1 AND l.ts>?2", seen),
        "later": one("SELECT COUNT(*) FROM conversation_saved s LEFT JOIN conversation_reminders r ON r.reader=s.reader AND r.post_id=s.post_id \
            WHERE s.reader=?1 AND s.state='open' AND COALESCE(s.remind_at, r.due_at)<=?2", now_ms()),
        "drafts": one("SELECT (SELECT COUNT(*) FROM conversation_drafts WHERE reader=?1) + (SELECT COUNT(*) FROM conversation_scheduled WHERE author_key=?1 AND (state='failed' OR (state='pending' AND ?2>0)))", 1)});
}
