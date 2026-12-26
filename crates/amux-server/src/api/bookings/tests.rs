use super::*;
use crate::api::standing_approvals::tests::{call, test_state};

const W: &[(&str, &str)] = &[("content-type", "application/json"), ("x-amux-session", "helper")];
const P: &[(&str, &str)] = &[("content-type", "application/json")];

async fn event(app: &Router, extra: Value) -> String {
    let mut v = json!({"name": "Intro call", "place": "phone", "minutes": 30, "every": 30, "notice": 0, "days": 30, "active": true});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let (s, r) = call(app, "POST", "/api/bookings/types", P, Some(v)).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    r["type"]["slug"].as_str().unwrap().to_string()
}
async fn open_times(app: &Router, slug: &str) -> Vec<i64> {
    let (s, r) = call(app, "GET", &format!("/pub/book/api/times/{slug}?from={}&to={}", now(), now() + 14 * 86400), P, None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    r["times"].as_array().unwrap().iter().map(|t| t["at"].as_i64().unwrap()).collect()
}
fn guest(at: i64, who: &str) -> Value {
    json!({"at": at, "name": who, "email": format!("{who}@example.com"), "answers": [""]})
}

#[tokio::test]
async fn a_guest_books_moves_and_cancels_and_the_time_follows() {
    let app = routes().with_state(test_state());
    let slug = event(&app, json!({})).await;
    assert_eq!(slug, "intro-call");
    let t = open_times(&app, &slug).await;
    let book = format!("/pub/book/api/book/{slug}");
    let (s, r) = call(&app, "POST", &book, P, Some(guest(t[0], "ada"))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert!(!open_times(&app, &slug).await.contains(&t[0]));
    let key = r["manage"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
    let (s, r) = call(&app, "POST", &book, P, Some(guest(t[0], "bob"))).await;
    assert_eq!((s, r["code"].as_str()), (StatusCode::CONFLICT, Some("taken")));

    let (s, r) = call(&app, "POST", &format!("/pub/book/api/m/{key}/move"), P, Some(json!({"at": t[2]}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let after = open_times(&app, &slug).await;
    assert!(after.contains(&t[0]) && !after.contains(&t[2]), "the old time opens and the new one closes");
    let (_, r) = call(&app, "GET", "/api/bookings/meetings", P, None).await;
    assert_eq!(r["meetings"][0]["moved_from"], t[0]);
    assert!(r["meetings"][0]["key"].is_null(), "the guest's key never reaches the dashboard");

    let wrong = format!("{}.{}", key.split('.').next().unwrap(), "0".repeat(32));
    assert_eq!(call(&app, "POST", &format!("/pub/book/api/m/{wrong}/cancel"), P, Some(json!({}))).await.0, StatusCode::NOT_FOUND);
    assert_eq!(call(&app, "POST", &format!("/pub/book/api/m/{key}/cancel"), P, Some(json!({"reason": "ill"}))).await.0, StatusCode::OK);
    assert!(open_times(&app, &slug).await.contains(&t[2]));
}

#[tokio::test]
async fn the_page_promises_an_invitation_only_when_google_sends_one() {
    let app = routes().with_state(test_state());
    let slug = event(&app, json!({"place": "meet"})).await;
    for (account, invite, want) in [("", true, false), ("me@example.com", false, false), ("me@example.com", true, true)] {
        let set = json!({"name": "Me", "welcome": "", "account": account, "invite": invite, "check": []});
        let (s, r) = call(&app, "PUT", "/api/bookings/settings", P, Some(set)).await;
        assert_eq!(s, StatusCode::OK, "{r}");
        let (_, r) = call(&app, "GET", &format!("/pub/book/api/type/{slug}"), P, None).await;
        assert_eq!(r["host"]["invites"], want, "{account} {invite}");
    }
}

#[tokio::test]
async fn many_guests_at_once_get_one_booking() {
    let app = routes().with_state(test_state());
    let slug = event(&app, json!({})).await;
    let t = open_times(&app, &slug).await[0];
    let all = (0..12).map(|i| {
        let (app, path) = (app.clone(), format!("/pub/book/api/book/{slug}"));
        let ip = format!("203.0.113.{i}");
        async move { call(&app, "POST", &path, &[("content-type", "application/json"), ("x-forwarded-for", ip.as_str())], Some(guest(t, &format!("g{i}")))).await.0 }
    });
    let got = futures::future::join_all(all).await;
    assert_eq!(got.iter().filter(|s| **s == StatusCode::OK).count(), 1, "{got:?}");
    assert_eq!(got.iter().filter(|s| **s == StatusCode::CONFLICT).count(), 11);
}

#[tokio::test]
async fn a_group_event_takes_its_seats() {
    let app = routes().with_state(test_state());
    let slug = event(&app, json!({"seats": 2})).await;
    let t = open_times(&app, &slug).await[0];
    let path = format!("/pub/book/api/book/{slug}");
    for (who, want) in [("a", StatusCode::OK), ("b", StatusCode::OK), ("c", StatusCode::CONFLICT)] {
        assert_eq!(call(&app, "POST", &path, P, Some(guest(t, who))).await.0, want, "{who}");
    }
}

#[tokio::test]
async fn a_one_time_link_opens_an_off_page_once() {
    let app = routes().with_state(test_state());
    let slug = event(&app, json!({"active": false})).await;
    assert_eq!(call(&app, "GET", &format!("/pub/book/api/type/{slug}"), P, None).await.0, StatusCode::NOT_FOUND);
    let (_, all) = call(&app, "GET", "/api/bookings", P, None).await;
    let id = all["types"][0]["id"].as_str().unwrap();
    let (_, l) = call(&app, "POST", &format!("/api/bookings/types/{id}/link"), P, Some(json!({}))).await;
    let once = l["id"].as_str().unwrap();
    let (_, r) = call(&app, "GET", &format!("/pub/book/api/times/{slug}?once={once}&from={}&to={}", now(), now() + 7 * 86400), P, None).await;
    let mut g = guest(r["times"][0]["at"].as_i64().unwrap(), "ada");
    g["once"] = json!(once);
    let path = format!("/pub/book/api/book/{slug}");
    assert_eq!(call(&app, "POST", &path, P, Some(g.clone())).await.0, StatusCode::OK);
    assert_eq!(call(&app, "POST", &path, P, Some(g)).await.0, StatusCode::GONE);
}

#[tokio::test]
async fn a_worker_drafts_and_a_person_publishes() {
    let app = routes().with_state(test_state());
    let (s, r) = call(&app, "POST", "/api/bookings/types", W, Some(json!({"name": "Draft"}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let id = r["type"]["id"].as_str().unwrap();
    let (s, r) = call(&app, "PATCH", &format!("/api/bookings/types/{id}"), W, Some(json!({"active": true}))).await;
    assert_eq!((s, r["code"].as_str()), (StatusCode::FORBIDDEN, Some("person_only")));
    assert_eq!(call(&app, "PATCH", &format!("/api/bookings/types/{id}"), W, Some(json!({"about": "Hi"}))).await.0, StatusCode::OK);
}

#[tokio::test]
async fn bad_input_is_refused_and_a_poll_hides_addresses() {
    let app = routes().with_state(test_state());
    let slug = event(&app, json!({"questions": [{"label": "Why?", "required": true}]})).await;
    let t = open_times(&app, &slug).await[0];
    let path = format!("/pub/book/api/book/{slug}");
    for (field, v, code) in [("email", json!("a@b"), "email"), ("email", json!("a@b.co\nBcc: x@y.z"), "email"), ("name", json!(" "), "name"), ("answers", json!([]), "answers"), ("at", json!(t + 60), "taken")] {
        let mut g = guest(t, "ada");
        g["answers"] = json!(["ok"]);
        g[field] = v;
        let (_, r) = call(&app, "POST", &path, P, Some(g)).await;
        assert_eq!(r["code"], code);
    }
    let (_, r) = call(&app, "POST", "/api/bookings/polls", P, Some(json!({"name": "Offsite", "minutes": 60, "times": [t, t + 3600]}))).await;
    let id = r["poll"]["id"].as_str().unwrap();
    assert_eq!(call(&app, "POST", &format!("/pub/book/api/poll/{id}"), P, Some(json!({"name": "Ada", "email": "ada@example.com", "times": [t, 5]}))).await.0, StatusCode::OK);
    let (_, r) = call(&app, "GET", &format!("/pub/book/api/poll/{id}"), P, None).await;
    assert_eq!(r["votes"][0]["times"], json!([t]));
    assert!(!r.to_string().contains("ada@example.com"));
}

#[test]
fn a_machine_with_an_odd_time_zone_name_still_offers_times() {
    for (raw, want) in [("/UTC", "UTC"), ("", "UTC"), ("Mars/Base\n", "UTC"), ("America/New_York\n", "America/New_York")] {
        assert_eq!(known_tz(raw.into()), want, "{raw:?}");
    }
}

#[test]
fn free_declined_and_all_day_events_leave_time_open() {
    let e = |x: Value| { let mut v = json!({"event_id": "e", "start_time": "2027-01-05T10:00:00Z", "end_time": "2027-01-05T11:00:00Z", "status": "confirmed", "all_day": false}); v.as_object_mut().unwrap().extend(x.as_object().unwrap().clone()); v };
    let n = |x: Value| busy_of(&json!({"events": [e(x)]})).len();
    assert_eq!(n(json!({})), 1);
    for x in [json!({"transparency": "transparent"}), json!({"self_response": "declined"}), json!({"all_day": true}), json!({"status": "cancelled"})] {
        assert_eq!(n(x.clone()), 0, "{x}");
    }
}
