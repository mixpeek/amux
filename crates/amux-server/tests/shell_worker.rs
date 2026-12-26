//! A plain shell is the worker, even at an empty prompt. Use a private socket,
//! fixture home and real HTTP/WebSocket API. Never attach to a developer's fleet.
#![cfg(unix)]
use amux_server::api::{router, AppState};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{process::Command, sync::Arc, time::Duration};
use tokio_tungstenite::tungstenite::Message;

struct PrivateSocket(std::path::PathBuf);
impl Drop for PrivateSocket {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(&self.0)
            .arg("kill-server")
            .output();
    }
}

async fn wait_running(client: &reqwest::Client, root: &str, name: &str, running: bool) {
    for _ in 0..100 {
        let rows: Vec<Value> = client
            .get(format!("{root}/sessions"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(row) = rows
            .iter()
            .find(|v| v["name"] == name && v["running"] == running)
        {
            assert_eq!(row["worker_type"], "shell");
            assert_eq!(row["provider"], "shell");
            assert_eq!(row["isolated"], true);
            return;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    panic!("{name} did not reach running={running}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_and_scratch_shells_accept_only_terminal_input() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("SKIP: no tmux on this machine");
        return;
    }
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join(".amux");
    let dir = tmp.path().join("chosen folder");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let uid = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    let _guard = PrivateSocket(tmp.path().join(format!("tmux-{}/default", uid.trim())));
    unsafe {
        std::env::remove_var("TMUX");
        std::env::set_var("TMUX_TMPDIR", tmp.path());
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("AMUX_HOME", &home);
        std::env::set_var("AMUX_START_MEM_GATE", "0");
        std::env::set_var("AMUX_ALLOW_TMUX_SPAWN_FROM_TEST_HOME", "1");
        std::env::set_var("SHELL", "/bin/sh");
        std::env::set_var("AMUX_CLAUDE_CMD", "/no-agent-in-this-test");
    }
    // A key from the Scope tab, and a value amux keeps to itself.
    std::fs::write(home.join("amux.env"), "DEPLOY_KEY=\"k 1\"\nAMUX_TOKEN=\"private\"\n").unwrap();
    let app = router(AppState {
        store: Arc::new(amux_server::db::Store::open(&home.join("t.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = format!("http://{addr}/api");
    let client = reqwest::Client::new();
    let post = |path: &str, body: Value| client.post(format!("{root}/{path}")).json(&body).send();
    let refused = post(
        "sessions",
        json!({"worker_type":"shell","name":"bad","prompt":"echo bad"}),
    )
    .await
    .unwrap();
    assert_eq!(refused.status(), 400);
    assert!(!home.join("sessions/bad.env").exists());
    for scratch in [false, true] {
        let (path, body) = if scratch {
            (
                "work",
                json!({"worker_type":"shell","text":"","dir":dir,"request_id":"open-once"}),
            )
        } else {
            (
                "sessions",
                json!({"worker_type":"shell","name":"named-shell","dir":dir,"yolo":true}),
            )
        };
        let made = post(path, body.clone())
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let name = made["name"].as_str().unwrap();
        if scratch {
            let twice: Value = post(path, body).await.unwrap().json().await.unwrap();
            assert_eq!(twice["name"], name);
        }
        wait_running(&client, &root, name, true).await;
        let cfg = std::fs::read_to_string(home.join(format!("sessions/{name}.env"))).unwrap();
        assert!(!cfg.contains("CC_MODEL=") && !cfg.contains("CC_FLAGS="));
        assert_eq!(cfg.contains("CC_WORK="), scratch);
        let session = format!("sessions/{name}");
        for (verb, input) in [
            ("send", json!({"text":"touch injected"})),
            ("keys", json!({"keys":"Enter"})),
            ("answer", json!({"cancel":true})),
        ] {
            let r = post(&format!("{session}/{verb}"), input).await.unwrap();
            assert_eq!(r.status(), 409, "{}", r.text().await.unwrap());
        }
        let attach = || {
            post(
                "terminal/create",
                json!({"worker":name, "cols":98, "rows":31}),
            )
        };
        for turn in 0..2 {
            // An extra Start on a live, idle shell must preserve its exported variables.
            if turn == 1 {
                post(&format!("{session}/start"), json!({}))
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap();
            }
            let opened: Value = attach()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let id = opened["id"].as_str().unwrap();
            let (mut ws, _) =
                tokio_tungstenite::connect_async(format!("ws://{addr}/api/terminal/{id}/ws"))
                    .await
                    .unwrap();
            let command = if turn == 0 {
                "export KEPT=42; printf '%s%s[%s%s]' live $KEPT \"$DEPLOY_KEY\" \"$AMUX_TOKEN$CC_DIR\" > proof\r"
            } else {
                "printf '%s%s' kept $KEPT > proof\r"
            };
            ws.send(Message::Binary(command.as_bytes().to_vec()))
                .await
                .unwrap();
            let expected = if turn == 0 { "live42[k 1]" } else { "kept42" };
            let mut output = Vec::new();
            for _ in 0..100 {
                if std::fs::read_to_string(dir.join("proof")).unwrap_or_default() == expected {
                    break;
                }
                if let Ok(Some(Ok(Message::Binary(b)))) =
                    tokio::time::timeout(Duration::from_millis(100), ws.next()).await
                {
                    output.extend_from_slice(&b);
                }
            }
            assert_eq!(
                std::fs::read_to_string(dir.join("proof")).unwrap_or_default(),
                expected,
                "{}",
                String::from_utf8_lossy(&output)
            );
            assert!(!dir.join("injected").exists());
            drop(ws);
            wait_running(&client, &root, name, true).await;
        }
        post(&format!("{session}/stop"), json!({}))
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        wait_running(&client, &root, name, false).await;
    }
    server.abort();
}
