#[cfg(test)]
use super::*;
use axum::body::Body;
use axum::http::Request;
use std::sync::Mutex;
use tower::ServiceExt;

/// Keeps what would have been emailed.
#[derive(Default)]
struct Box_ {
    sent: Mutex<Vec<mail::Mail>>,
    none: bool,
    two: bool,
    /// The mail server takes no attachments.
    small: bool,
    fail: Mutex<bool>,
}

#[async_trait::async_trait]
impl mail::Mailer for Box_ {
    fn accounts(&self) -> Vec<String> {
        if self.none { vec![] } else if self.two { vec!["outreach@contoso.test".into(), "ada@contoso.test".into()] } else { vec!["ada@contoso.test".into()] }
    }
    async fn send(&self, m: &mail::Mail) -> Result<(), String> {
        if *self.fail.lock().unwrap() {
            return Err("the mail server is down".into());
        }
        if self.small && !m.attachments.is_empty() {
            return Err("the mail server refused it: permanent error (552): the message is too large for this mailbox".into());
        }
        self.sent.lock().unwrap().push(m.clone());
        Ok(())
    }
}

struct Fx {
    app: Router,
    ctx: Ctx,
    mail: Arc<Box_>,
    _dir: tempfile::TempDir,
}

fn fx_with(b: Box_, env: &str) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("server.env"), format!("AMUX_SIGN_URL=https://sign.contoso.test\nAMUX_SIGN_TIMESTAMP_URL=off\nAMUX_SIGN_ORG=Contoso\n{env}")).unwrap();
    let mail = Arc::new(b);
    let parts = Parts { home: dir.path().into(), mailer: mail.clone() };
    let st = crate::api::standing_approvals::tests::test_state();
    let ctx = parts.ctx(&st.store).unwrap();
    Fx { app: routes(parts).with_state(st), ctx, mail, _dir: dir }
}
fn fx() -> Fx {
    fx_with(Box_::default(), "")
}

type H<'a> = &'a [(&'a str, &'a str)];

impl Fx {
    async fn raw(&self, method: &str, path: &str, h: H<'_>, body: Vec<u8>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = Request::builder().method(method).uri(path).header("user-agent", "Mozilla/5.0 (iPhone) Safari/605").header("x-forwarded-for", "6.6.6.6, 203.0.113.9");
        if !h.iter().any(|(k, _)| *k == "content-type") {
            b = b.header("content-type", "application/json");
        }
        for (k, v) in h {
            b = b.header(*k, *v);
        }
        let r = self.app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
        let (st, hd) = (r.status(), r.headers().clone());
        (st, hd, axum::body::to_bytes(r.into_body(), 64 << 20).await.unwrap().to_vec())
    }
    async fn call(&self, method: &str, path: &str, h: H<'_>, body: Value) -> (StatusCode, Value) {
        let b = if body.is_null() { vec![] } else { body.to_string().into_bytes() };
        let (s, _, b) = self.raw(method, path, h, b).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }
    async fn ok(&self, method: &str, path: &str, h: H<'_>, body: Value) -> Value {
        let (s, v) = self.call(method, path, h, body).await;
        assert!(s.is_success(), "{method} {path}: {s} {v}");
        v
    }
    /// Wait for background work, then do whatever is left.
    async fn settle(&self) {
        finish::tick(&self.ctx).await;
    }
    fn mails(&self, to: &str) -> Vec<mail::Mail> {
        self.mail.sent.lock().unwrap().iter().filter(|m| m.to == to).cloned().collect()
    }
    /// The token in the newest email to someone.
    fn link(&self, to: &str) -> String {
        let m = self.mails(to).into_iter().rev().find(|m| m.plain.contains("/pub/sign/#")).expect("a link was emailed");
        m.plain.split("/pub/sign/#").nth(1).unwrap().split_whitespace().next().unwrap().to_string()
    }
    async fn code(&self, to: &str, link: &str) -> String {
        self.ok("POST", "/pub/sign/api/code", &[("x-sign-link", link)], Value::Null).await;
        self.mails(to).last().unwrap().subject.split(' ').next().unwrap().to_string()
    }
    /// A document for these people, one signature each, saved and ready to send.
    async fn ready(&self, people: &[(&str, &str)]) -> String {
        let (s, _, b) = self.raw("POST", "/api/signatures?name=Master%20agreement.pdf", &[("content-type", "application/pdf")], pdf::tests::sample(&[(612.0, 792.0, 0, None)])).await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(s, StatusCode::CREATED, "{v}");
        assert_eq!(v["title"], "Master agreement");
        let id = v["id"].as_str().unwrap().to_string();
        let signers: Vec<Value> = people.iter().enumerate().map(|(i, (n, e))| json!({"id": format!("{}", i + 1), "name": n, "email": e, "role": "Party"})).collect();
        let fields: Vec<Value> = people.iter().enumerate().flat_map(|(i, _)| {
            let y = 100.0 + 80.0 * i as f32;
            [json!({"id": format!("s{i}"), "kind": "signature", "signer": format!("{}", i + 1), "page": 1, "x": 80, "y": y, "w": 180, "h": 40}),
             json!({"id": format!("d{i}"), "kind": "date", "signer": format!("{}", i + 1), "page": 1, "x": 300, "y": y, "w": 90, "h": 18})]
        }).collect();
        self.ok("PATCH", &format!("/api/signatures/{id}"), &[], json!({"signers": signers, "fields": fields, "message": "Please sign <b>soon</b>"})).await;
        id
    }
    async fn session(&self, to: &str) -> (String, Value) {
        let link = self.link(to);
        let code = self.code(to, &link).await;
        let v = self.ok("POST", "/pub/sign/api/verify", &[("x-sign-link", &link)], json!({ "code": code })).await;
        (link, v)
    }
    async fn sign(&self, to: &str, name: &str, field: &str) -> (StatusCode, Value) {
        let (link, v) = self.session(to).await;
        self.submit(&link, &v, name, json!({ field: ink() })).await
    }
    async fn submit(&self, link: &str, v: &Value, name: &str, values: Value) -> (StatusCode, Value) {
        self.call("POST", "/pub/sign/api/submit", &[("x-sign-link", link), ("x-sign-session", v["session"].as_str().unwrap())],
            json!({ "name": name, "consent": true, "sha256": v["sha256"], "values": values })).await
    }
}

fn ink() -> String {
    use base64::Engine;
    format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(pdf::tests::scribble(300, 90)))
}

const ZOE: (&str, &str) = ("Zoë Müller", "zoe@fabrikam.test");
const SAM: (&str, &str) = ("Sam Lee", "sam@contoso.test");

#[tokio::test]
async fn two_people_sign_in_order_and_everyone_gets_the_sealed_pdf() {
    let f = fx();
    let id = f.ready(&[ZOE, SAM]).await;
    let v = f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    assert_eq!((v["status"].as_str(), v["signers"][0]["state"].as_str(), v["signers"][1]["state"].as_str()), (Some("sent"), Some("sent"), Some("waiting")));
    f.settle().await;
    assert_eq!((f.mails(ZOE.1).len(), f.mails(SAM.1).len()), (1, 0), "only whose turn it is");
    let m = &f.mails(ZOE.1)[0];
    assert!(m.html.contains("Please sign &lt;b&gt;soon&lt;/b&gt;") && m.html.contains("https://sign.contoso.test/pub/sign/#"), "{}", m.html);

    // The link alone says what it is about and nothing more.
    let link = f.link(ZOE.1);
    let h: H = &[("x-sign-link", &link)];
    let o = f.ok("POST", "/pub/sign/api/open", h, Value::Null).await;
    assert_eq!((o["state"].as_str(), o["email_hint"].as_str(), o["session"].is_null()), (Some("sign"), Some("z•••@fabrikam.test"), true));
    assert_eq!(f.call("GET", "/pub/sign/api/document", h, Value::Null).await.0, StatusCode::UNAUTHORIZED);

    let (link, v) = f.session(ZOE.1).await;
    let s = v["session"].as_str().unwrap();
    let auth: H = &[("x-sign-link", &link), ("x-sign-session", s)];
    let (st, hd, b) = f.raw("GET", "/pub/sign/api/document", auth, vec![]).await;
    assert_eq!((st, hd["content-type"].to_str().unwrap()), (StatusCode::OK, "application/pdf"));
    assert_eq!(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&b)), v["sha256"].as_str().unwrap());
    assert_eq!(v["fields"].as_array().unwrap().len(), 2, "her own fields only");

    // Everything a page could get wrong is refused with a reason.
    for (values, name, want) in [(json!({}), "Zoë Müller", "“"), (json!({"s0": ink()}), " ", "name"), (json!({"s0": "data:image/png;base64,AAAA"}), "Z", "picture"), (json!({"s1": ink()}), "Z", "not yours")] {
        let (st, r) = f.submit(&link, &v, name, values).await;
        assert!(st.is_client_error() && (want == "“" || r["error"].as_str().unwrap().contains(want)), "{st} {r}");
    }
    let (st, r) = f.submit(&link, &v, "Zoë Müller", json!({"s0": ink()})).await;
    assert_eq!((st, r["everyone"].as_bool()), (StatusCode::OK, Some(false)), "{r}");
    assert_eq!(f.submit(&link, &v, "Zoë Müller", json!({"s0": ink()})).await.0, StatusCode::UNAUTHORIZED, "the session was spent");
    f.settle().await;
    assert!(f.mails(SAM.1)[0].subject.starts_with("Please sign"));

    assert_eq!(f.sign(SAM.1, "Sam Lee", "s1").await.0, StatusCode::OK);
    f.settle().await;
    let d = f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await;
    assert_eq!((d["status"].as_str(), d["history_whole"].as_bool()), (Some("completed"), Some(true)), "{d}");
    let kinds: Vec<&str> = d["history"].as_array().unwrap().iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["created", "sent", "emailed", "opened", "code_sent", "verified", "signed", "emailed", "code_sent", "verified", "signed", "completed", "emailed", "emailed", "emailed"]);
    let signed = d["history"].as_array().unwrap().iter().find(|e| e["kind"] == "signed").unwrap();
    assert_eq!((signed["ip"].as_str(), signed["actor"].as_str()), (Some("203.0.113.9"), Some("signer:zoe@fabrikam.test")), "the address the proxy saw, not the one claimed");

    let (_, _, b) = f.raw("GET", &format!("/api/signatures/{id}/finished"), &[], vec![]).await;
    assert!(seal::check(&b).intact);
    assert_eq!(pdf::open(&b).unwrap().1.pages.len(), 2, "the page and its certificate");
    for to in [ZOE.1, SAM.1, "ada@contoso.test"] {
        let m = f.mails(to).pop().unwrap();
        assert_eq!((m.attachments.len(), m.attachments[0].filename.as_str()), (1, "Master agreement (signed).pdf"), "{to}");
        assert_eq!(m.attachments[0].data, b);
    }
    let sha = d["finished"].as_str().unwrap();
    assert_eq!(f.ok("POST", "/pub/sign/api/check", &[], json!({ "sha256": sha })).await["genuine"], true);
    assert_eq!(f.ok("POST", "/pub/sign/api/check", &[], json!({ "sha256": "0".repeat(64) })).await["genuine"], false);
    // The signer can come back for it, with a new code.
    assert_eq!(f.ok("POST", "/pub/sign/api/open", &[("x-sign-link", &link)], Value::Null).await["state"], "completed");
    let a = f.ok("GET", &format!("/api/signatures/{id}/audit"), &[], Value::Null).await;
    assert_eq!((a["finished_file"]["seal"]["intact"].as_bool(), a["document"]["signers"][0]["passcode"].is_null()), (Some(true), true));
}

#[tokio::test]
async fn a_worker_drafts_and_sends_inside_but_a_person_sends_outside() {
    let f = fx_with(Box_::default(), "AMUX_INTERNAL_EMAIL_DOMAINS=contoso.test\n");
    let w: H = &[("x-amux-session", "legal-bot")];
    let out = f.ready(&[ZOE]).await;
    let (st, v) = f.call("POST", &format!("/api/signatures/{out}/send"), w, Value::Null).await;
    assert_eq!((st, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("person_sends")), "{v}");
    f.settle().await;
    assert!(f.mails(ZOE.1).is_empty());
    let inside = f.ready(&[SAM]).await;
    let v = f.ok("POST", &format!("/api/signatures/{inside}/send"), w, Value::Null).await;
    assert_eq!(v["sent_by"], "worker:legal-bot");
    assert_eq!(f.call("PUT", "/api/signatures/config", w, json!({"org": "x"})).await.0, StatusCode::FORBIDDEN);
    f.ok("POST", &format!("/api/signatures/{out}/send"), &[], Value::Null).await;
    let (st, _) = f.call("POST", &format!("/api/signatures/{out}/void"), w, json!({"reason": "x"})).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_link_is_one_signers_and_stops_when_it_is_replaced() {
    let f = fx();
    let id = f.ready(&[ZOE]).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    let link = f.link(ZOE.1);
    let mut p: Vec<&str> = link.split('.').collect();
    p[1] = "2";
    let mut cut = link.clone();
    cut.pop();
    for bad in [p.join("."), cut, "x.1.1.y".into(), String::new()] {
        let (st, v) = f.call("POST", "/pub/sign/api/open", &[("x-sign-link", &bad)], Value::Null).await;
        assert_eq!((st, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("bad_link")), "{bad}");
    }
    let (_, v) = f.session(ZOE.1).await;
    let s = v["session"].as_str().unwrap().to_string();
    // The address was wrong: the old link, and the session it opened, end.
    f.ok("POST", &format!("/api/signatures/{id}/signers/1"), &[], json!({"email": "zoe@new.test"})).await;
    f.settle().await;
    let (st, v) = f.call("GET", "/pub/sign/api/document", &[("x-sign-link", &link), ("x-sign-session", &s)], Value::Null).await;
    assert_eq!((st, v["code"].as_str()), (StatusCode::FORBIDDEN, Some("replaced_link")));
    assert_eq!(f.sign("zoe@new.test", "Zoë", "s0").await.0, StatusCode::OK);
}

#[tokio::test]
async fn wrong_codes_run_out_and_a_code_works_once() {
    let f = fx();
    let id = f.ready(&[ZOE]).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    let link = f.link(ZOE.1);
    let h: H = &[("x-sign-link", &link)];
    let code = f.code(ZOE.1, &link).await;
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for _ in 0..5 {
        assert_eq!(f.call("POST", "/pub/sign/api/verify", h, json!({"code": wrong})).await.1["code"], "wrong_code");
    }
    assert_eq!(f.call("POST", "/pub/sign/api/verify", h, json!({"code": code})).await.1["code"], "code_expired", "five wrong tries end a code");
    assert_eq!(f.call("POST", "/pub/sign/api/code", h, Value::Null).await.1["code"], "just_sent");
    let key = f.ctx.keys.clone();
    let doc = id.clone();
    store::write(&f.ctx.store, move |c| {
        c.execute("UPDATE sig_codes SET at=at-60", [])?;
        let h = key.tag("codes", &[&doc, "1.1", "123456"]);
        c.execute("INSERT INTO sig_codes (doc_id,link,at,hash) VALUES (?1,'1.1',?2,?3)", rusqlite::params![doc, store::now(), h])?;
        Ok(())
    }).await.unwrap();
    f.ok("POST", "/pub/sign/api/verify", h, json!({"code": "123 456"})).await;
    assert_eq!(f.call("POST", "/pub/sign/api/verify", h, json!({"code": "123456"})).await.1["code"], "code_expired", "a code works once");
    let doc = id.clone();
    store::write(&f.ctx.store, move |c| {
        for _ in 0..15 {
            c.execute("INSERT INTO sig_codes (doc_id,link,at) VALUES (?1,'1.1',?2)", rusqlite::params![doc, store::now()])?;
        }
        Ok(())
    }).await.unwrap();
    assert_eq!(f.call("POST", "/pub/sign/api/code", h, Value::Null).await.1["code"], "locked");
}

#[tokio::test]
async fn a_changed_record_or_history_is_refused() {
    let f = fx();
    let id = f.ready(&[ZOE]).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    let sql = |q: &'static str| { let s = f.ctx.store.clone(); async move { store::write(&s, move |c| Ok(c.execute(q, [])?)).await.unwrap() } };
    assert_eq!(sql("DELETE FROM sig_events WHERE seq=(SELECT MAX(seq) FROM sig_events)").await, 1);
    let d = f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await;
    assert_eq!(d["history_whole"], false, "a removed entry shows");
    sql("UPDATE sig_docs SET body=replace(body,'fabrikam','evil')").await;
    let (st, v) = f.call("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await;
    assert_eq!((st, v["code"].as_str()), (StatusCode::CONFLICT, Some("record_changed")));
    let l = f.ok("GET", "/api/signatures", &[], Value::Null).await;
    assert_eq!((l["documents"].as_array().unwrap().len(), l["unreadable"][0].as_str()), (0, Some(id.as_str())), "listed as unreadable, not missing");
}

#[tokio::test]
async fn a_stored_pdf_that_changed_is_never_signed() {
    let f = fx();
    let id = f.ready(&[ZOE]).await;
    let d = f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await;
    std::fs::write(seal::dir(&f.ctx.home).join("files").join(format!("{}.pdf", d["source"].as_str().unwrap())), b"other").unwrap();
    assert_eq!(f.call("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await.1["code"], "file_changed");
}

#[tokio::test]
async fn declining_or_cancelling_ends_it_for_everyone() {
    let f = fx();
    let id = f.ready(&[ZOE, SAM]).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    let (link, v) = f.session(ZOE.1).await;
    let h: H = &[("x-sign-link", &link), ("x-sign-session", v["session"].as_str().unwrap())];
    assert_eq!(f.call("POST", "/pub/sign/api/decline", h, json!({"reason": " "})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    f.ok("POST", "/pub/sign/api/decline", h, json!({"reason": "Wrong price"})).await;
    f.settle().await;
    assert!(f.mails(SAM.1).is_empty(), "never sent to Sam, so nothing to tell");
    let m = f.mails("ada@contoso.test").pop().unwrap();
    assert!(m.subject.starts_with("Declined") && m.plain.contains("Wrong price"));
    assert_eq!(f.call("POST", &format!("/api/signatures/{id}/remind"), &[], json!({})).await.0, StatusCode::CONFLICT);

    let c = f.ok("POST", &format!("/api/signatures/{id}/copy"), &[], Value::Null).await;
    assert_eq!((c["status"].as_str(), c["fields"].as_array().unwrap().len()), (Some("draft"), 4));
    let id = c["id"].as_str().unwrap();
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    f.ok("POST", &format!("/api/signatures/{id}/void"), &[], json!({"reason": "Sent in error"})).await;
    f.settle().await;
    assert!(f.mails(ZOE.1).pop().unwrap().subject.starts_with("Cancelled"));
    let link = f.link(ZOE.1);
    assert_eq!(f.call("POST", "/pub/sign/api/code", &[("x-sign-link", &link)], Value::Null).await.1["code"], "not_open");
    assert_eq!(f.call("DELETE", &format!("/api/signatures/{id}"), &[], Value::Null).await.0, StatusCode::CONFLICT, "a sent document is a record");
}

#[tokio::test]
async fn mail_that_fails_is_retried_and_shown_to_the_sender() {
    let f = fx();
    *f.mail.fail.lock().unwrap() = true;
    let id = f.ready(&[ZOE]).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    let d = f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await;
    assert_eq!((d["mail_problems"][0]["error"].as_str(), d["mail_problems"][0]["gave_up"].as_bool()), (Some("the mail server is down"), Some(false)));
    *f.mail.fail.lock().unwrap() = false;
    store::write(&f.ctx.store, |c| Ok(c.execute("UPDATE sig_mail SET next_at=0", [])?)).await.unwrap();
    f.settle().await;
    assert_eq!(f.mails(ZOE.1).len(), 1);
    assert_eq!(f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await["mail_problems"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn a_signed_pdf_the_mail_server_finds_too_large_goes_as_a_link() {
    let f = fx_with(Box_ { small: true, ..Box_::default() }, "");
    let id = f.ready(&[ZOE]).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    assert_eq!(f.sign(ZOE.1, "Zoë Quill", "s0").await.0, StatusCode::OK);
    f.settle().await;
    let m = f.mails(ZOE.1).pop().unwrap();
    assert!(m.attachments.is_empty() && m.plain.contains("Download it here: https://sign.contoso.test/pub/sign") && !m.plain.contains("is attached"), "{}", m.plain);
    assert_eq!(f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await["mail_problems"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn reminders_go_out_and_a_late_document_expires() {
    let f = fx();
    let id = f.ready(&[ZOE]).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    let past = |days: i64| { let f = &f; let id = id.clone(); async move {
        store::change(&f.ctx.store, &f.ctx.keys, &id, move |_, d, _| {
            d.expires_at = d.expires_at.map(|t| t - days * 86400);
            for s in &mut d.signers { s.invited_at = s.invited_at.map(|t| t - days * 86400); s.reminded_at = s.reminded_at.map(|t| t - days * 86400); }
            Ok(())
        }).await.unwrap(); f.settle().await } };
    past(3).await;
    assert!(f.mails(ZOE.1).pop().unwrap().subject.starts_with("Reminder"));
    f.settle().await;
    assert_eq!(f.mails(ZOE.1).len(), 2, "one reminder, not one a minute");
    past(30).await;
    assert_eq!(f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await["status"], "expired");
    assert!(f.mails("ada@contoso.test").pop().unwrap().subject.starts_with("Expired"));
}

#[tokio::test]
async fn with_no_email_a_passcode_and_a_copied_link_are_enough() {
    let f = fx_with(Box_ { none: true, ..Box_::default() }, "");
    let id = f.ready(&[ZOE]).await;
    let (_, v) = f.call("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    assert!(v["error"].as_str().unwrap().contains("Give them a passcode"), "{v}");
    let who = |p: &str| json!({"signers": [{"id": "1", "name": "Zoë", "email": "zoe@fabrikam.test", "verify": "passcode", "passcode": p}]});
    assert_eq!(f.call("PATCH", &format!("/api/signatures/{id}"), &[], who("abc")).await.1["code"], "short_passcode");
    let v = f.ok("PATCH", &format!("/api/signatures/{id}"), &[], who("blue otter 9")).await;
    assert!(v["signers"][0]["passcode"].is_null() && v["signers"][0]["has_passcode"] == true);
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    let v = f.ok("POST", &format!("/api/signatures/{id}/signers/1/link"), &[], Value::Null).await;
    assert_eq!(v["reach"], "public");
    let link = v["url"].as_str().unwrap().split('#').nth(1).unwrap().to_string();
    let h: H = &[("x-sign-link", &link)];
    assert_eq!(f.call("POST", "/pub/sign/api/verify", h, json!({"code": "guess"})).await.1["code"], "wrong_code");
    let v = f.ok("POST", "/pub/sign/api/verify", h, json!({"code": "blue otter 9"})).await;
    // A name the document's font cannot draw needs a picture of it: here only the signature is one.
    assert_eq!(f.submit(&link, &v, "山田太郎", json!({"s0": ink()})).await.0, StatusCode::OK);
    f.settle().await;
    assert_eq!(f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await["status"], "completed");
}

#[tokio::test]
async fn with_several_accounts_the_sender_chooses_and_nothing_is_guessed() {
    let f = fx_with(Box_ { two: true, ..Box_::default() }, "");
    let id = f.ready(&[ZOE]).await;
    let (_, v) = f.call("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    assert_eq!(v["error"], "Choose the address this is sent from.");
    f.ok("PATCH", &format!("/api/signatures/{id}"), &[], json!({"sender": {"name": "Ada", "email": "ada@contoso.test"}})).await;
    f.ok("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await;
    f.settle().await;
    assert_eq!(f.mails(ZOE.1)[0].from, "ada@contoso.test");
    let f = fx_with(Box_ { two: true, ..Box_::default() }, "AMUX_SIGN_FROM=ada@contoso.test\n");
    let id = f.ready(&[ZOE]).await;
    assert_eq!(f.ok("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await["sender"]["email"], "ada@contoso.test");
}

#[tokio::test]
async fn a_member_of_one_group_has_the_documents_they_started_and_no_others() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("server.env"), "AMUX_SIGN_URL=https://sign.contoso.test\nAMUX_SIGN_FROM=ada@contoso.test\n").unwrap();
    let parts = Parts { home: dir.path().into(), mailer: Arc::new(Box_ { two: true, ..Box_::default() }) };
    let st = crate::api::standing_approvals::tests::test_state();
    let (ctx, mail) = (parts.ctx(&st.store).unwrap(), Arc::new(Box_::default()));
    let f = Fx { app: routes(parts).with_state(st.clone()), ctx, mail, _dir: dir };
    let as_member = |email: &str, group: &str| {
        let mut h = HeaderMap::new();
        crate::api::org::stamp_member_headers(&mut h, email, &crate::api::org::parse_member_scope(if group.is_empty() { "global" } else { "group" }, group).unwrap());
        h
    };
    let pairs = |h: &HeaderMap| h.iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string())).collect::<Vec<_>>();
    let (sam, pat, everyone) = (as_member("sam@contoso.test", "ops"), as_member("pat@contoso.test", "ops"), as_member("lee@contoso.test", ""));
    let (sp, pp) = (pairs(&sam), pairs(&pat));
    let (sh, ph): (Vec<_>, Vec<_>) = (sp.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect(), pp.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect());
    let owners = f.ready(&[ZOE]).await;
    f.ok("POST", &format!("/api/signatures/{owners}/template"), &[], json!({"name": "Form"})).await;
    let form = f.ok("GET", "/api/signatures/templates", &sh, Value::Null).await["templates"][0]["id"].as_str().unwrap().to_string();
    let theirs = f.ok("POST", "/api/signatures", &sh, json!({"template": form})).await;
    let id = theirs["id"].as_str().unwrap().to_string();
    assert_eq!(theirs["created_by"], "member:sam@contoso.test");

    let ids = |v: Value| v["documents"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(ids(f.ok("GET", "/api/signatures", &sh, Value::Null).await), [id.clone()]);
    assert!(ids(f.ok("GET", "/api/signatures", &ph, Value::Null).await).is_empty());
    assert_eq!(ids(f.ok("GET", "/api/signatures", &[], Value::Null).await).len(), 2, "the owner sees them all");

    let may = |h: &HeaderMap, m: Method, p: &str| member_may(&st, &f.ctx.home, h, &m, &format!("/api/signatures{p}"));
    for tail in ["", "/source", "/finished", "/audit", "/send", "/void", "/signers/1/link"] {
        assert!(may(&sam, Method::POST, &format!("/{id}{tail}")) && may(&everyone, Method::POST, &format!("/{owners}{tail}")), "{tail}");
        assert!(!may(&sam, Method::GET, &format!("/{owners}{tail}")) && !may(&pat, Method::POST, &format!("/{id}{tail}")), "{tail}");
    }
    for (m, p, ok) in [(Method::GET, "", true), (Method::POST, "/", true), (Method::GET, "/config", true), (Method::GET, "/templates", true), (Method::PUT, "/config", false),
        (Method::POST, "/config/test", false), (Method::DELETE, "/templates/x", false), (Method::DELETE, "", false), (Method::GET, "/no-such", false)] {
        assert_eq!(may(&sam, m.clone(), p), ok, "{m} {p}");
    }

    assert_eq!(f.call("POST", "/api/signatures", &sh, json!({"path": "/etc/hosts"})).await.1["code"], "upload_it");
    let edit = format!("/api/signatures/{id}");
    assert_eq!(f.call("PATCH", &edit, &sh, json!({"sender": {"name": "Sam", "email": "outreach@contoso.test"}})).await.1["code"], "not_your_mailbox");
    f.ok("PATCH", &edit, &sh, json!({"sender": {"name": "Sam", "email": "ada@contoso.test"}})).await;
    let c = f.ok("GET", "/api/signatures/config", &sh, Value::Null).await;
    assert_eq!((&c["accounts"], &c["settings"]["from"]), (&json!(["ada@contoso.test"]), &json!("")));
    assert_eq!(f.ok("GET", "/api/signatures/config", &[], Value::Null).await["accounts"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_template_keeps_the_layout_and_no_people() {
    let f = fx();
    let id = f.ready(&[ZOE, SAM]).await;
    let t = f.ok("POST", &format!("/api/signatures/{id}/template"), &[], json!({"name": "NDA"})).await;
    let d = f.ok("POST", "/api/signatures", &[], json!({"template": t["id"], "title": "NDA with Fabrikam"})).await;
    assert_eq!((d["fields"].as_array().unwrap().len(), d["signers"][0]["email"].as_str(), d["signers"][0]["role"].as_str(), d["title"].as_str()), (4, Some(""), Some("Party"), Some("NDA with Fabrikam")));
    assert_eq!(f.ok("GET", "/api/signatures/templates", &[], Value::Null).await["templates"][0]["roles"].as_array().unwrap().len(), 2);
    f.ok("DELETE", &format!("/api/signatures/templates/{}", t["id"].as_str().unwrap()), &[], Value::Null).await;
    f.ok("DELETE", &format!("/api/signatures/{id}"), &[], Value::Null).await;
    assert_eq!(f.call("GET", &format!("/api/signatures/{id}"), &[], Value::Null).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_draft_says_everything_that_is_missing() {
    let f = fx();
    let (_, _, b) = f.raw("POST", "/api/signatures?name=x.pdf", &[("content-type", "application/pdf")], pdf::tests::sample(&[(612.0, 792.0, 0, None)])).await;
    let id = serde_json::from_slice::<Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(f.call("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await.1["error"], "Add someone to sign it.");
    f.ok("PATCH", &format!("/api/signatures/{id}"), &[], json!({"signers": [{"id": "1", "name": "", "email": "nope"}]})).await;
    let v = f.call("POST", &format!("/api/signatures/{id}/send"), &[], Value::Null).await.1;
    assert_eq!(v["error"], "Signer 1 needs a name. Signer 1 needs an email address. Place a signature field for Signer 1.");
    let off = json!({"fields": [{"id": "a", "kind": "signature", "signer": "1", "page": 1, "x": 600, "y": 10, "w": 100, "h": 30}]});
    assert_eq!(f.call("PATCH", &format!("/api/signatures/{id}"), &[], off).await.1["code"], "bad_field");
    let (st, _, _) = f.raw("POST", "/api/signatures?name=x.pdf", &[("content-type", "application/pdf")], b"hello".to_vec()).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_page_can_load_nothing_from_elsewhere_and_cannot_be_framed() {
    let f = fx();
    let (st, h, _) = f.raw("GET", "/pub/sign/", &[], vec![]).await;
    let csp = h["content-security-policy"].to_str().unwrap();
    assert!(st.is_success() && csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'") && !csp.contains("http"), "{csp}");
    assert_eq!((h["referrer-policy"].to_str().unwrap(), h["cache-control"].to_str().unwrap()), ("no-referrer", "no-store"));
    for a in ["sign.js", "sign.css", "pdf.mjs", "pdf.worker.mjs", "inter.woff2", "caveat.woff2", "dancing-script.woff2", "homemade-apple.woff2"] {
        assert_eq!(f.raw("GET", &format!("/pub/sign/a/{a}"), &[], vec![]).await.0, StatusCode::OK, "{a}");
    }
    assert_eq!(f.raw("GET", "/pub/sign/a/..%2f..%2fapp.js", &[], vec![]).await.0, StatusCode::NOT_FOUND);
}

#[test]
fn an_address_only_this_network_reaches_is_called_private() {
    for (url, want) in [("https://sign.contoso.com", Reach::Public), ("https://203.0.113.4:8443/", Reach::Public), ("https://mac.tail1.ts.net:8824", Reach::Private), ("http://100.100.3.4", Reach::Private),
        ("https://localhost:8824", Reach::Private), ("https://[fd00::1]:8824", Reach::Private), ("https://192.168.1.4", Reach::Private), ("https://studio.local", Reach::Private), ("", Reach::None)] {
        assert_eq!(reach(url), want, "{url}");
    }
}

#[test]
fn an_email_address_is_checked_before_it_can_reach_a_header() {
    for ok in ["a@b.co", "zoë@example.com", "a.b+c@sub.example.org"] { assert!(email_ok(ok), "{ok}"); }
    for bad in ["", "a", "a@b", "a@@b.co", "a@b.co,c@d.co", "a@b.co\r\nBcc: x@y.z", "a b@c.co", "<a@b.co>", "a@.co"] { assert!(!email_ok(bad), "{bad}"); }
}
