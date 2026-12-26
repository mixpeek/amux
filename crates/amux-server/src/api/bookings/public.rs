//! The guest's side: a page and the calls it makes. No amux sign-in, so nothing
//! here answers with more than a guest should see: no other guest, no reason a time
//! is busy, no event type that is off.

use super::*;
use axum::extract::{ConnectInfo, DefaultBodyLimit};
use axum::http::header;
use axum::Extension;
use std::collections::HashMap;
use std::net::SocketAddr;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/pub/book", get(|| async { axum::response::Redirect::permanent("/pub/book/") }))
        .route("/pub/book/", get(embeddable))
        .route("/pub/book/{slug}", get(embeddable))
        .route("/pub/book/m/{key}", get(private))
        .route("/pub/book/poll/{id}", get(private))
        .route("/pub/book/a/{file}", get(asset))
        .route("/pub/book/api/home", get(home))
        .route("/pub/book/api/type/{slug}", get(event))
        .route("/pub/book/api/times/{slug}", get(free))
        .route("/pub/book/api/book/{slug}", post(book))
        .route("/pub/book/api/m/{key}", get(mine))
        .route("/pub/book/api/m/{key}/cancel", post(cancel_mine))
        .route("/pub/book/api/m/{key}/move", post(move_mine))
        .route("/pub/book/api/poll/{id}", get(see_poll).post(vote))
        .layer(DefaultBodyLimit::max(32 * 1024))
}

fn guarded(kind: &'static str, cache: &'static str, framed: bool, body: &'static str) -> Response {
    let csp = format!("default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors {}", if framed { "*" } else { "'none'" });
    ([(header::CONTENT_TYPE, kind.to_string()), (header::CACHE_CONTROL, cache.into()), (header::CONTENT_SECURITY_POLICY, csp),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()), (header::REFERRER_POLICY, "no-referrer".into())], body).into_response()
}
const HTML: &str = include_str!("page/index.html");
/// A booking page can sit inside the owner's own site.
async fn embeddable() -> Response {
    guarded("text/html; charset=utf-8", "no-store", true, HTML)
}
async fn private() -> Response {
    guarded("text/html; charset=utf-8", "no-store", false, HTML)
}
async fn asset(AxPath(f): AxPath<String>) -> Response {
    match f.as_str() {
        "book.js" => guarded("text/javascript; charset=utf-8", "no-cache", false, include_str!("page/book.js")),
        "book.css" => guarded("text/css; charset=utf-8", "no-cache", false, include_str!("page/book.css")),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;
static TRIES: std::sync::LazyLock<Mutex<HashMap<String, (i64, u32)>>> = std::sync::LazyLock::new(Default::default);

/// Writes per address in ten minutes.
fn slow(h: &HeaderMap, peer: &Peer) -> Res<()> {
    const MAX: u32 = 30;
    let ip = peer.as_ref().map(|Extension(ConnectInfo(a))| a.ip().to_canonical());
    // Behind this machine's own proxy the caller is the last address it recorded.
    let who = match ip {
        Some(ip) if !ip.is_loopback() => ip.to_string(),
        _ => h.get("x-forwarded-for").and_then(|v| v.to_str().ok()).and_then(|v| v.rsplit(',').next()).unwrap_or("local").trim().to_string(),
    };
    let t = now();
    let mut m = TRIES.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() > 10_000 {
        m.retain(|_, (until, _)| *until > t);
    }
    let e = m.entry(who).or_insert((t + 600, 0));
    if e.0 <= t {
        *e = (t + 600, 0);
    }
    e.1 += 1;
    if e.1 > MAX {
        tracing::warn!(verdict = "booking_rate_limited", measured = true, n_considered = e.1, "a guest address is over the limit");
        return Err(No(StatusCode::TOO_MANY_REQUESTS, "slow_down", "Too many tries. Wait ten minutes and try again.".into()));
    }
    Ok(())
}

fn shown(t: &EventType) -> Value {
    json!({"slug": t.slug, "name": t.name, "about": t.about, "color": t.color, "minutes": t.rules.minutes, "place": t.place,
        "place_detail": if t.place == "place" { t.place_detail.as_str() } else { "" }, "questions": t.questions, "guests": t.guests, "seats": t.rules.seats, "then": t.then})
}
fn host(s: &Settings) -> Value {
    // Whether Google writes to the guest. Without it the page must not promise an invitation.
    json!({"name": s.name, "welcome": s.welcome, "invites": !s.account.is_empty() && s.invite, "front": front(&crate::config::amux_home())})
}

async fn home(State(st): State<AppState>) -> Res<Json<Value>> {
    read(&st, |c| {
        let list: Vec<EventType> = all(c, "SELECT body FROM bk_types ORDER BY position", [])?;
        Ok(Json(json!({"host": host(&settings(c)?), "types": list.iter().filter(|t| t.active && !t.unlisted).map(shown).collect::<Vec<_>>()})))
    }).await
}

#[derive(Deserialize, Default)]
struct Ask {
    #[serde(default)]
    once: String,
    #[serde(default)]
    from: i64,
    #[serde(default)]
    to: i64,
    /// A booking being moved: `<id>.<key>`.
    #[serde(default)]
    moving: String,
}

/// A one-time link opens its event type while unused, even when the page is off.
fn open_type(c: &Connection, slug: &str, once: &str) -> rusqlite::Result<Res<EventType>> {
    let gone = || No::gone("This page isn't taking bookings. Ask the person who sent it for a new link.");
    let Some(t) = type_by(c, slug)? else { return Ok(Err(gone())) };
    if !once.is_empty() {
        let ok: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM bk_links WHERE id=?1 AND type_id=?2 AND used_by IS NULL)", [once, &t.id], |r| r.get(0))?;
        return Ok(if ok { Ok(t) } else { Err(No(StatusCode::GONE, "link_used", "This link was already used. Ask for a new one.".into())) });
    }
    Ok(if t.active { Ok(t) } else { Err(gone()) })
}

async fn event(State(st): State<AppState>, AxPath(slug): AxPath<String>, Query(q): Query<Ask>) -> Res<Json<Value>> {
    read(&st, move |c| {
        let t = match open_type(c, &slug, &q.once)? { Ok(t) => t, Err(e) => return Ok(Err(e)) };
        Ok(Ok(Json(json!({"host": host(&settings(c)?), "type": shown(&t)}))))
    }).await?
}

async fn free(State(st): State<AppState>, AxPath(slug): AxPath<String>, Query(q): Query<Ask>) -> Res<Json<Value>> {
    let (from, to) = (q.from.max(now()), q.to.min(q.from.max(now()) + 45 * 86400));
    let (t, set, except) = read(&st, move |c| {
        if !q.moving.is_empty() {
            let b = match by_key(c, &q.moving)? { Ok(b) => b, Err(e) => return Ok(Err(e)) };
            return Ok(match type_by(c, &b.type_id)? { Some(t) => Ok((t, settings(c)?, b.id)), None => Err(No::gone("That event type is gone.")) });
        }
        Ok(match open_type(c, &slug, &q.once)? { Ok(t) => Ok((t, settings(c)?, String::new())), Err(e) => Err(e) })
    }).await??;
    if from >= to {
        return Ok(Json(json!({"times": []})));
    }
    let b = busy(&st, &set, from - 86400, to + 86400).await?;
    read(&st, move |c| Ok(Json(json!({"times": times(c, &t, from, to, &b, &except)?})))).await
}

fn email_ok(s: &str) -> bool {
    let Some((a, d)) = s.split_once('@') else { return false };
    !a.is_empty() && d.contains('.') && !d.starts_with('.') && !d.ends_with('.') && s.len() < 255
        && s.chars().all(|c| !c.is_whitespace() && !c.is_control() && !",;<>()\"".contains(c)) && !d.contains('@')
}

#[derive(Deserialize)]
struct Book {
    at: i64,
    name: String,
    email: String,
    #[serde(default)]
    guests: Vec<String>,
    #[serde(default)]
    tz: String,
    #[serde(default)]
    answers: Vec<String>,
    #[serde(default)]
    once: String,
}

fn taken() -> No {
    No(StatusCode::CONFLICT, "taken", "Someone just took that time. Pick another.".into())
}

async fn book(State(st): State<AppState>, peer: Peer, h: HeaderMap, AxPath(slug): AxPath<String>, Json(r): Json<Book>) -> Res<Json<Value>> {
    slow(&h, &peer)?;
    let (name, email) = (r.name.trim().chars().take(120).collect::<String>(), r.email.trim().to_string());
    if name.is_empty() {
        return Err(No::bad("name", "Enter your name."));
    }
    if !email_ok(&email) {
        return Err(No::bad("email", "Enter your email address."));
    }
    if r.guests.len() > 10 || r.guests.iter().any(|g| !email_ok(g.trim())) {
        return Err(No::bad("guests", "Check the guests' email addresses. Up to 10."));
    }
    let (s2, once) = (slug.clone(), r.once.clone());
    let (t, set) = read(&st, move |c| Ok(match open_type(c, &s2, &once)? { Ok(t) => Ok((t, settings(c)?)), Err(e) => Err(e) })).await??;
    let mut answers = vec![];
    for (i, q) in t.questions.iter().enumerate() {
        let a: String = r.answers.get(i).map(|a| a.trim().chars().take(2000).collect()).unwrap_or_default();
        if q.required && a.is_empty() {
            return Err(No::bad("answers", format!("Answer: {}", q.label)));
        }
        answers.push((q.label.clone(), a));
    }
    let b = busy(&st, &set, r.at - 86400, r.at + 86400).await?;
    let made = write(&st, move |c| {
        // Again, now that nothing else can write.
        let t = match open_type(c, &slug, &r.once)? { Ok(t) => t, Err(e) => return Ok(Err(e)) };
        if !times(c, &t, r.at, r.at + 1, &b, "")?.iter().any(|s| s.at == r.at) {
            return Ok(Err(taken()));
        }
        let x = Booking {
            id: new_id(16), type_id: t.id.clone(), type_name: t.name.clone(), starts: r.at, ends: r.at + t.rules.minutes as i64 * 60, status: "confirmed".into(),
            name, email, guests: if t.guests { r.guests.iter().map(|g| g.trim().to_string()).collect() } else { vec![] },
            tz: r.tz.chars().take(64).collect(), answers, key: new_id(32), made: now(), via: if r.once.is_empty() { "page".into() } else { "once".into() },
            calendar: if set.account.is_empty() { "none".into() } else { "pending".into() }, ..Default::default()
        };
        put_booking(c, &x)?;
        if !r.once.is_empty() {
            c.execute("UPDATE bk_links SET used_by=?1 WHERE id=?2", [&x.id, &r.once])?;
        }
        Ok(Ok((x, t)))
    }).await;
    if let Err(e) = &made {
        tracing::info!(code = e.1, verdict = "booking_refused", measured = true, n_considered = 1, "a booking was refused");
    }
    let (x, t) = made?;
    tracing::info!(booking = %x.id, event_type = %t.slug, verdict = "booking_made", measured = true, n_considered = 1, "a guest booked a time");
    sync_calendar(&st, &x.id).await;
    let id = x.id.clone();
    let x = read(&st, move |c| booking(c, &id)).await?.unwrap_or(x);
    Ok(Json(json!({"booking": own(&x, &t), "manage": format!("/pub/book/m/{}.{}", x.id, x.key), "then": t.then})))
}

fn own(b: &Booking, t: &EventType) -> Value {
    json!({"starts": b.starts, "ends": b.ends, "status": b.status, "name": b.name, "email": b.email, "event": b.type_name, "slug": t.slug, "minutes": t.rules.minutes,
        "place": t.place, "place_detail": t.place_detail, "meet": b.meet, "invited": b.calendar == "ok", "canceled_by": b.canceled_by, "moved_from": b.moved_from, "color": t.color})
}

/// `<id>.<key>`, compared in constant time.
fn by_key(c: &Connection, k: &str) -> rusqlite::Result<Res<Booking>> {
    let bad = || No::gone("This link doesn't work. Open it again from your invitation.");
    let Some((id, key)) = k.split_once('.') else { return Ok(Err(bad())) };
    let Some(b) = booking(c, id)? else { return Ok(Err(bad())) };
    let same = b.key.len() == key.len() && b.key.bytes().zip(key.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0;
    Ok(if same && !b.key.is_empty() { Ok(b) } else { Err(bad()) })
}

async fn mine(State(st): State<AppState>, AxPath(k): AxPath<String>) -> Res<Json<Value>> {
    read(&st, move |c| {
        let b = match by_key(c, &k)? { Ok(b) => b, Err(e) => return Ok(Err(e)) };
        let t = type_by(c, &b.type_id)?.unwrap_or_default();
        Ok(Ok(Json(json!({"host": host(&settings(c)?), "type": shown(&t), "booking": own(&b, &t)}))))
    }).await?
}

async fn cancel_mine(State(st): State<AppState>, peer: Peer, h: HeaderMap, AxPath(k): AxPath<String>, Json(r): Json<Reason>) -> Res<Json<Value>> {
    slow(&h, &peer)?;
    let b = read(&st, move |c| by_key(c, &k)).await??;
    if b.ends < now() {
        return Err(No::bad("past", "This meeting is over."));
    }
    cancel_booking(&st, b.id, "guest", r.reason).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct Move {
    at: i64,
}
async fn move_mine(State(st): State<AppState>, peer: Peer, h: HeaderMap, AxPath(k): AxPath<String>, Json(r): Json<Move>) -> Res<Json<Value>> {
    slow(&h, &peer)?;
    let set = read(&st, settings).await?;
    let b = busy(&st, &set, r.at - 86400, r.at + 86400).await?;
    let id = write(&st, move |c| {
        let mut x = match by_key(c, &k)? { Ok(b) => b, Err(e) => return Ok(Err(e)) };
        if x.status != "confirmed" || x.starts < now() {
            return Ok(Err(No::bad("closed", "This meeting can't be moved any more.")));
        }
        let Some(t) = type_by(c, &x.type_id)? else { return Ok(Err(No::gone("That event type is gone."))) };
        if !times(c, &t, r.at, r.at + 1, &b, &x.id)?.iter().any(|s| s.at == r.at) {
            return Ok(Err(taken()));
        }
        (x.moved_from, x.starts, x.ends) = (Some(x.starts), r.at, r.at + t.rules.minutes as i64 * 60);
        put_booking(c, &x)?;
        Ok(Ok(x.id))
    }).await?;
    sync_calendar(&st, &id).await;
    Ok(Json(json!({"ok": true})))
}

async fn see_poll(State(st): State<AppState>, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    read(&st, move |c| {
        let Some(p) = poll(c, &id)? else { return Ok(Err(No::gone("This poll is gone."))) };
        // Names and choices, as a group picking a time expects. Never addresses.
        let v: Vec<Value> = votes(c, &id)?.into_iter().map(|v| json!({"name": v["name"], "times": v["times"]})).collect();
        Ok(Ok(Json(json!({"host": host(&settings(c)?), "poll": p, "votes": v}))))
    }).await?
}

#[derive(Deserialize)]
struct Vote {
    name: String,
    email: String,
    times: Vec<i64>,
}
async fn vote(State(st): State<AppState>, peer: Peer, h: HeaderMap, AxPath(id): AxPath<String>, Json(v): Json<Vote>) -> Res<Json<Value>> {
    slow(&h, &peer)?;
    let (name, email) = (v.name.trim().chars().take(120).collect::<String>(), v.email.trim().to_lowercase());
    if name.is_empty() || !email_ok(&email) {
        return Err(No::bad("who", "Enter your name and email address."));
    }
    write(&st, move |c| {
        let Some(p) = poll(c, &id)? else { return Ok(Err(No::gone("This poll is gone."))) };
        if !p.open {
            return Ok(Err(No::bad("closed", "This poll is closed.")));
        }
        let n: i64 = c.query_row("SELECT COUNT(*) FROM bk_votes WHERE poll_id=?1 AND email<>?2", [&id, &email], |r| r.get(0))?;
        if n >= 200 {
            return Ok(Err(No::bad("full", "This poll has all the votes it can take.")));
        }
        let times: Vec<i64> = v.times.into_iter().filter(|t| p.times.contains(t)).collect();
        c.execute("INSERT INTO bk_votes(poll_id,email,body) VALUES(?1,?2,?3) ON CONFLICT(poll_id,email) DO UPDATE SET body=excluded.body",
            params![id, email, json!({"name": name, "email": email, "times": times}).to_string()])?;
        Ok(Ok(Json(json!({"ok": true}))))
    }).await
}
