//! `amux board` inside an isolated worker names that worker (2026-12-21).
//!
//! An isolated launch clears AMUX_SESSION and AMUX_WORKER and leaves the name
//! in AMUX_ISOLATED_WORKER. A nameless call reads as the owner at a terminal,
//! so the worker's cards were the owner's and its Board switch was never
//! asked. This runs the real script against a listener and reads the headers.

use std::io::{Read, Write};
use std::process::Command;

fn headers_sent(env: &[(&str, &str)]) -> String {
    let cli = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../amux");
    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            if tx.send(String::from_utf8_lossy(&got).to_lowercase()).is_err() {
                return;
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]");
        }
    });
    let mut cmd = Command::new("bash");
    cmd.arg(&cli)
        .args(["board", "ls"])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("CC_HOME", home.path().join(".amux"))
        .env("AMUX_API", &api)
        .env("AMUX_URL", &api)
        .current_dir(home.path());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run ./amux");
    let seen: String = rx.try_iter().filter(|r| r.contains("/api/board")).collect();
    assert!(!seen.is_empty(), "the CLI never asked the board: {}", String::from_utf8_lossy(&out.stderr));
    seen
}

#[test]
fn an_isolated_workers_board_calls_carry_its_own_name() {
    let raw = headers_sent(&[("AMUX_ISOLATED_WORKER", "raw-lane")]);
    assert!(raw.contains("x-amux-session: raw-lane"), "{raw}");
    let plain = headers_sent(&[]);
    assert!(!plain.contains("raw-lane"), "control, no name set: {plain}");
    let named = headers_sent(&[("AMUX_SESSION", "ordinary"), ("AMUX_ISOLATED_WORKER", "raw-lane")]);
    assert!(named.contains("x-amux-session: ordinary"), "a name already set wins: {named}");
}
