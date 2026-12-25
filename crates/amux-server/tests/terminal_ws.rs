//! The dashboard terminal's WebSocket (api/terminal.rs) through the SHIPPED
//! router, over a real socket. The module test drives terminal::routes() on
//! its own; this one proves `api::router()` mounts `/api/terminal/{id}/ws`, that
//! a same-origin HTTP/1.1 upgrade is accepted and carries a real shell, that a
//! foreign origin is refused, and that the hand-kept ROUTE_TABLE (what
//! /api/debug/routes prints) lists it. 6433c4d3f shipped the route with no
//! table row, so the debug listing said the socket did not exist.
//!
//! Browsers open this socket over HTTP/1.1. A GET with upgrade headers over
//! HTTP/2 answers 405 here and on /api/rt alike: HTTP/2 WebSockets need
//! extended CONNECT, which the server does not offer.

use amux_server::api::request_log::ROUTE_TABLE;
use amux_server::api::{router, AppState};
use futures::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_socket_is_mounted_in_the_real_router_and_guards_its_origin() {
    let entry = ROUTE_TABLE.iter().find(|e| e.path == "/api/terminal/{id}/ws");
    assert!(entry.is_some_and(|e| e.methods == ["GET"]), "ROUTE_TABLE lists GET /api/terminal/{{id}}/ws");

    let dir = tempfile::tempdir().unwrap();
    let store = amux_server::db::Store::open(&dir.path().join("t.db")).unwrap();
    let app = router(AppState {
        store: std::sync::Arc::new(store),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // A real shell, created the way the dashboard creates one.
    let created: serde_json::Value = reqwest::Client::new()
        .post(format!("http://{addr}/api/terminal/create"))
        .json(&serde_json::json!({"cols": 80, "rows": 24}))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["id"].as_str().expect("a pty id").to_string();

    // Same origin: upgraded, and the shell answers over it.
    let mut req = format!("ws://{addr}/api/terminal/{id}/ws").into_client_request().unwrap();
    req.headers_mut().insert("origin", format!("http://{addr}").parse().unwrap());
    let (mut sock, resp) = tokio_tungstenite::connect_async(req).await.expect("same-origin upgrade");
    assert_eq!(resp.status().as_u16(), 101);
    sock.send(Message::Binary(b"echo ROUTED_''OK\r".to_vec())).await.unwrap();
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&seen).contains("ROUTED_OK") {
        match tokio::time::timeout_at(deadline, sock.next()).await {
            Ok(Some(Ok(Message::Binary(b)))) => seen.extend_from_slice(&b),
            Ok(Some(Ok(_))) => {}
            other => panic!("no shell output over the routed socket: {other:?}"),
        }
    }
    sock.send(Message::Binary(b"exit\r".to_vec())).await.unwrap();

    // Another origin: refused before any upgrade.
    let mut req = format!("ws://{addr}/api/terminal/{id}/ws").into_client_request().unwrap();
    req.headers_mut().insert("origin", "https://evil.example".parse().unwrap());
    match tokio_tungstenite::connect_async(req).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => assert_eq!(r.status().as_u16(), 403),
        other => panic!("a foreign origin must be refused with 403, got {:?}", other.map(|(_, r)| r.status())),
    }
}
