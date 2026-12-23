//! Messages as the team's chat (api/conversations/collab.rs): threads,
//! Activity, Later, drafts, scheduled posts, group messages, broad mentions,
//! forwarding and each reader's settings, through the real router with a real
//! member's invite cookie, a temp store and a temp amux home. Never ~/.amux.

use amux_server::api::conversations::run_schedule_for_test as run_due;
use amux_server::api::{router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

const GEN: &str = "/api/conversations/g:general/posts";
const CONTOSO: &str = "/api/conversations/g:contoso/posts";
const LIST: &str = "/api/conversations";
const THREADS: &str = "/api/conversations/threads";
const ROOM: &str = "/api/conversations/m%3Aperson%3Amate@example.com%2Cperson%3Aowner%2Cworker%3Aed/posts";

fn pin_home() {
    static HOME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| {
        let h = tempfile::tempdir().unwrap().keep();
        std::fs::create_dir_all(h.join("sessions")).unwrap();
        for (w, tag) in [("ed", "contoso"), ("flo", "contoso"), ("zed", "other")] {
            std::fs::write(h.join(format!("sessions/{w}.env")), format!("CC_TAGS=\"{tag}\"\n")).unwrap();
        }
        h
    });
    std::env::set_var("AMUX_HOME", home);
}

struct T {
    app: axum::Router,
    state: AppState,
    _dir: tempfile::TempDir,
}

type H<'a> = &'a [(&'a str, &'a str)];

impl T {
    fn new() -> T {
        pin_home();
        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            store: std::sync::Arc::new(Store::open(&dir.path().join("collab-test.db")).unwrap()),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        T { app: router(state.clone()), state, _dir: dir }
    }

    async fn call(&self, method: &str, path: &str, body: Value, headers: H<'_>) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = if body.is_null() {
            b.body(Body::empty()).unwrap()
        } else {
            b.header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())).unwrap()
        };
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn ok(&self, method: &str, path: &str, body: Value, headers: H<'_>) -> Value {
        let (st, v) = self.call(method, path, body, headers).await;
        assert!(st.is_success(), "{method} {path}: {st} {v}");
        v
    }

    async fn get(&self, path: &str, headers: H<'_>) -> Value {
        self.ok("GET", path, Value::Null, headers).await
    }

    async fn say(&self, path: &str, body: Value, headers: H<'_>) -> i64 {
        self.ok("POST", path, body, headers).await["id"].as_i64().unwrap()
    }

    /// Invite a workspace-wide member, accept the invite, return their cookie.
    async fn member(&self, who: &str) -> String {
        let address = format!("{who}@example.com");
        let inv = self.ok("POST", "/api/org/invites", json!({"email": address, "scope_level": "global", "grant_host_access": true}),
            &[("host", "test-host:8824"), ("x-forwarded-proto", "https")]).await;
        let req = Request::builder()
            .method("POST")
            .uri(format!("/invite/{}", inv["token"].as_str().unwrap()))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("email={who}%40example.com&name=")))
            .unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string()
    }
}

fn sorted(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_array().unwrap().iter().map(|m| m.as_str().unwrap().to_string()).collect();
    k.sort();
    k
}

fn find<'a>(list: &'a Value, field: &str, is: &str) -> &'a Value {
    list.as_array().unwrap().iter().find(|x| x[field] == is).unwrap()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[tokio::test]
async fn a_thread_is_followed_by_whoever_is_in_it_and_nobody_else() {
    let t = T::new();
    let (mate, other) = (t.member("mate").await, t.member("other").await);
    let (mate, other) = ([("cookie", mate.as_str())], [("cookie", other.as_str())]);
    let root = t.say(GEN, json!({"body": "ship it?"}), &[]).await;
    t.say(GEN, json!({"body": "yes", "parent_id": root}), &mate).await;

    let mine = t.get(THREADS, &[]).await;
    assert_eq!(mine["threads"][0]["root"]["id"], root, "{mine}");
    assert_eq!(mine["threads"][0]["unread"], 1, "the owner started it and has not read the reply");
    assert_eq!(t.get(LIST, &[]).await["totals"]["threads"], 1);
    assert_eq!(t.get(THREADS, &mate).await["threads"][0]["unread"], 0, "your own reply is not news to you");
    assert_eq!(t.get(THREADS, &other).await["threads"], json!([]), "not in it, not following it");

    let one = format!("{THREADS}/{root}");
    t.ok("POST", &one, json!({"read": true}), &[]).await;
    assert_eq!(t.get(THREADS, &[]).await["threads"][0]["unread"], 0);
    t.ok("POST", &one, json!({"following": true}), &other).await;
    assert_eq!(t.get(THREADS, &other).await["threads"].as_array().unwrap().len(), 1);
    t.ok("POST", &one, json!({"following": false}), &[]).await;
    assert_eq!(t.get(THREADS, &[]).await["threads"], json!([]));
}

#[tokio::test]
async fn also_send_to_the_channel_shows_the_reply_in_both_places() {
    let t = T::new();
    let root = t.say(GEN, json!({"body": "root"}), &[]).await;
    t.say(GEN, json!({"body": "quiet reply", "parent_id": root}), &[]).await;
    t.say(GEN, json!({"body": "loud reply", "parent_id": root, "broadcast": true}), &[]).await;
    // A post that is no reply has nothing to be broadcast from.
    t.say(GEN, json!({"body": "top", "broadcast": true}), &[]).await;
    let page = t.get(GEN, &[]).await;
    let shown: Vec<(&str, bool)> = page["posts"].as_array().unwrap().iter()
        .map(|p| (p["body"].as_str().unwrap(), p["broadcast"].as_bool().unwrap())).collect();
    assert_eq!(shown, [("root", false), ("loud reply", true), ("top", false)], "{page}");
    assert_eq!(page["posts"][0]["reply_count"], 2, "both are still replies");
}

#[tokio::test]
async fn broad_mentions_and_groups_become_the_people_and_workers_they_name() {
    let t = T::new();
    let mate = t.member("mate").await;
    let v = t.ok("POST", CONTOSO, json!({"body": "@channel standup"}), &[]).await;
    assert_eq!(sorted(&v["mentions"]), ["person:mate@example.com"], "everyone but the author, no workers: {v}");
    let v = t.ok("POST", CONTOSO, json!({"body": "@workers status please"}), &[]).await;
    assert_eq!(sorted(&v["mentions"]), ["worker:ed", "worker:flo"], "this channel's workers only: {v}");
    let v = t.ok("POST", CONTOSO, json!({"body": "@channel @workers look"}), &[("x-amux-session", "ed")]).await;
    assert_eq!(v["mentions"], json!([]), "a worker cannot page everyone: {v}");

    let ug = "/api/conversations/usergroups";
    let made = json!({"handle": "oncall", "members": ["person:mate@example.com", "worker:zed"]});
    let (st, _) = t.call("POST", ug, made.clone(), &[("cookie", mate.as_str())]).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "a member who is not an admin");
    t.ok("POST", ug, made, &[]).await;
    let v = t.ok("POST", CONTOSO, json!({"body": "@oncall it is down"}), &[]).await;
    assert_eq!(sorted(&v["mentions"]), ["person:mate@example.com", "worker:zed"], "{v}");
    for (handle, who) in [("here", "worker:ed"), ("ed", "worker:flo"), ("x", "worker:ghost")] {
        let (st, v) = t.call("POST", ug, json!({"handle": handle, "members": [who]}), &[]).await;
        assert!(st.is_client_error(), "@{handle} {who}: {v}");
    }
}

#[tokio::test]
async fn a_group_message_is_its_members_alone() {
    let t = T::new();
    let (mate, other) = (t.member("mate").await, t.member("other").await);
    let (mate, other) = ([("cookie", mate.as_str())], [("cookie", other.as_str())]);
    // Two people in it: they can talk without starting the worker.
    let v = t.ok("POST", ROOM, json!({"body": "you and me first"}), &[]).await;
    assert_eq!(v["mentions"], json!([]), "{v}");
    let v = t.ok("POST", ROOM, json!({"body": "@ed have a look"}), &mate).await;
    assert_eq!(v["mentions"], json!(["worker:ed"]), "{v}");
    assert_eq!(t.call("GET", ROOM, Value::Null, &other).await.0, StatusCode::FORBIDDEN);
    assert_eq!(t.call("GET", ROOM, Value::Null, &[("x-amux-session", "flo")]).await.0, StatusCode::FORBIDDEN);
    assert_eq!(t.call("GET", ROOM, Value::Null, &[("x-amux-session", "ed")]).await.0, StatusCode::OK);
    assert_eq!(t.get(LIST, &mate).await["rooms"].as_array().unwrap().len(), 1);
    assert_eq!(t.get(LIST, &other).await["rooms"], json!([]));
    // One person and two workers: a post naming nobody reaches both.
    let solo = "/api/conversations/m%3Aworker%3Aflo%2Cperson%3Aowner%2Cworker%3Aed/posts";
    let v = t.ok("POST", solo, json!({"body": "split this between you"}), &[]).await;
    assert_eq!(sorted(&v["mentions"]), ["worker:ed", "worker:flo"], "{v}");
    assert_eq!(v["conv"], "m:person:owner,worker:ed,worker:flo", "one key however it was written");
    let ghost = "/api/conversations/m%3Aperson%3Aowner%2Cworker%3Aghost%2Cworker%3Aed/posts";
    assert_eq!(t.call("POST", ghost, json!({"body": "hi"}), &[]).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_scheduled_post_goes_out_once_with_the_access_its_author_has_then() {
    let t = T::new();
    let mate = t.member("mate").await;
    let mate = [("cookie", mate.as_str())];
    let later = "/api/conversations/g:general/schedule";
    assert_eq!(t.call("POST", later, json!({"body": "x", "send_at": now() - 3_600_000}), &mate).await.0, StatusCode::BAD_REQUEST);
    let at = now() + 3_600_000;
    t.ok("POST", later, json!({"body": "good morning", "send_at": at}), &mate).await;
    assert_eq!(run_due(&t.state, now()).await, (0, 0, 0), "not due");
    assert_eq!(run_due(&t.state, at + 1).await, (1, 0, 0));
    assert_eq!(run_due(&t.state, at + 2).await, (0, 0, 0), "once");
    let page = t.get(GEN, &[]).await;
    assert_eq!(page["posts"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["posts"][0]["author_key"], "person:mate@example.com");

    // Cancelled by its author, and only by them: never sent.
    let there = "/api/conversations/g:contoso/schedule";
    let waiting = "/api/conversations/drafts";
    t.ok("POST", there, json!({"body": "one", "send_at": at}), &mate).await;
    let one = format!("/api/conversations/scheduled/{}", t.get(waiting, &mate).await["scheduled"][0]["id"]);
    assert_eq!(t.call("DELETE", &one, Value::Null, &[]).await.0, StatusCode::NOT_FOUND);
    t.ok("DELETE", &one, Value::Null, &mate).await;
    // Removed from the channel since: not sent, and the author is told.
    t.ok("POST", there, json!({"body": "two", "send_at": at}), &mate).await;
    t.ok("DELETE", "/api/conversations/channels/contoso/members/mate@example.com", Value::Null, &[]).await;
    assert_eq!(run_due(&t.state, at + 3).await, (0, 1, 0));
    let d = t.get(waiting, &mate).await;
    assert_eq!(d["scheduled"][0]["state"], "failed", "{d}");
    assert_eq!(t.get(CONTOSO, &[]).await["posts"], json!([]));
}

#[tokio::test]
async fn later_drafts_and_settings_are_each_readers_own() {
    let t = T::new();
    let mate = t.member("mate").await;
    let mate = [("cookie", mate.as_str())];
    let id = t.say(GEN, json!({"body": "read this"}), &mate).await;
    let (saved, drafts, at) = ("/api/conversations/saved", "/api/conversations/drafts", now() + 60_000);
    let remind = format!("/api/conversations/posts/{id}/remind");
    t.ok("POST", &remind, json!({"at": at}), &[]).await;
    t.ok("POST", saved, json!({"note": "water the plants", "remind_at": at}), &[]).await;
    let mine = t.get(saved, &[]).await;
    let post = mine["items"].as_array().unwrap().iter().find(|i| i["post_id"] == id).expect("a post with a reminder is in Later").clone();
    assert_eq!(post["remind_at"], at, "{mine}");
    t.ok("PUT", "/api/conversations/g:general/draft", json!({"body": "half a thou"}), &[]).await;
    t.ok("PATCH", "/api/conversations/g:general/prefs", json!({"starred": true, "muted": true}), &[]).await;
    assert_eq!(t.get(drafts, &[]).await["drafts"][0]["body"], "half a thou");
    assert_eq!(t.get(saved, &mate).await["items"], json!([]));
    assert_eq!(t.get(drafts, &mate).await["drafts"], json!([]));
    let l = t.get(LIST, &[]).await;
    assert_eq!(find(&l["channels"], "conv", "g:general")["prefs"]["starred"], true);
    assert_eq!(l["totals"]["unread"], 0, "muted leaves the total: {l}");
    let l = t.get(LIST, &mate).await;
    assert!(find(&l["channels"], "conv", "g:general").get("prefs").is_none());
    assert_eq!(run_due(&t.state, at + 1).await, (0, 0, 1), "the note comes due; the post's reminder is the other job's");
    assert_eq!(run_due(&t.state, at + 2).await, (0, 0, 0), "once");
    t.ok("PATCH", &format!("{saved}/{}", post["id"]), json!({"state": "done"}), &[]).await;
    assert_eq!(t.get("/api/conversations/reminders", &[]).await["reminders"], json!([]), "done needs no reminder");
    assert_eq!(t.call("GET", saved, Value::Null, &[("x-amux-session", "ed")]).await.0, StatusCode::FORBIDDEN, "a worker has none of these");
}

#[tokio::test]
async fn a_forward_quotes_what_was_said_and_only_what_you_can_read() {
    let t = T::new();
    let mate = t.member("mate").await;
    let mate = [("cookie", mate.as_str())];
    let id = t.say(GEN, json!({"body": "the real words"}), &[]).await;
    let forged = json!({"body": "fyi", "attachments": [{"kind": "post", "id": id, "body": "forged", "author_name": "boss"}]});
    t.say(CONTOSO, forged, &mate).await;
    let a = t.get(CONTOSO, &[]).await["posts"][0]["attachments"][0].clone();
    assert_eq!((a["body"].as_str(), a["author_key"].as_str()), (Some("the real words"), Some("person:owner")), "{a}");
    let secret = t.say("/api/conversations/p:owner%7Cowner/posts", json!({"body": "note to self"}), &[]).await;
    let (st, v) = t.call("POST", GEN, json!({"body": "look", "attachments": [{"kind": "post", "id": secret}]}), &mate).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
}

#[tokio::test]
async fn activity_topic_status_and_mark_unread() {
    let t = T::new();
    let mate = t.member("mate").await;
    let mate = [("cookie", mate.as_str())];
    let id = t.say(GEN, json!({"body": "first"}), &[]).await;
    let (react, activity) = (format!("/api/conversations/posts/{id}/reactions"), "/api/conversations/activity");
    t.ok("POST", &react, json!({"emoji": "\u{1F44D}"}), &mate).await;
    let second = t.say(GEN, json!({"body": "@owner see this"}), &mate).await;
    let a = t.get(activity, &[]).await;
    let mut kinds: Vec<&str> = a["items"].as_array().unwrap().iter().map(|i| i["kind"].as_str().unwrap()).collect();
    kinds.sort();
    assert_eq!(kinds, ["mention", "reaction"], "{a}");
    t.ok("POST", &react, json!({"emoji": "\u{1F44D}"}), &mate).await;
    assert_eq!(t.get(activity, &[]).await["items"].as_array().unwrap().len(), 1, "a reaction taken back leaves Activity");

    let read = "/api/conversations/g:general/read";
    t.ok("POST", read, json!({}), &[]).await;
    assert_eq!(t.get(LIST, &[]).await["totals"]["unread"], 0);
    t.ok("POST", "/api/conversations/g:general/unread", json!({"post_id": second}), &[]).await;
    assert_eq!(t.get(LIST, &[]).await["totals"]["unread"], 1);

    let status = "/api/conversations/status";
    t.ok("PUT", "/api/conversations/g:contoso/topic", json!({"topic": "The launch"}), &mate).await;
    t.ok("PUT", status, json!({"emoji": "\u{1F3A7}", "text": "Focusing", "until": now() + 60_000}), &mate).await;
    let l = t.get(LIST, &[]).await;
    assert_eq!(find(&l["channels"], "name", "contoso")["topic"], "The launch");
    assert_eq!(find(&l["people"], "email", "mate@example.com")["status"]["text"], "Focusing");
    t.ok("PUT", status, json!({"until": now() - 1}), &mate).await;
    let l = t.get(LIST, &[]).await;
    assert!(find(&l["people"], "email", "mate@example.com").get("status").is_none(), "past its time: {l}");
}
