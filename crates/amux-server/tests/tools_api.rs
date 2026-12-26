//! Outside apps (docs/design/external-tools.md): GET /api/tools reads the
//! installer's state honestly, the apps origin serves the installed browser build
//! and the dashboard's own origin does not, nothing
//! outside the build is reachable, and an installed app's file type may be
//! saved as bytes through PUT /api/file.

use amux_server::api::{apps_router, router, AppState};
use amux_server::db::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, String, String) {
    let res = app.clone().oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
    let st = res.status();
    let ct = res.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (st, ct, String::from_utf8_lossy(&b).to_string())
}

async fn put(app: &axum::Router, body: Value) -> StatusCode {
    let req = Request::put("/api/file").header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn installed_apps_are_listed_served_confined_and_savable() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("amux");
    // One test function: AMUX_HOME is process-wide and this binary holds only this test.
    std::env::set_var("AMUX_HOME", &home);
    // An amux checkout on this machine (AMUX_REPO_DIR, ~/Dev/amux) has an app
    // list of its own, and the first read below is of a machine with none.
    std::env::set_var("HOME", dir.path());
    std::env::remove_var("AMUX_REPO_DIR");
    std::env::remove_var("AMUX_REPO");
    // The dashboard address the requests below use. Unset, the port is 8823 and the
    // apps port after it is 8824, which reads as the dashboard's own.
    std::env::set_var("AMUX_RS_PORT", "8824");
    std::env::remove_var("AMUX_APPS_PORT");
    std::env::remove_var("AMUX_APPS_URL");
    let state = AppState {
        store: Arc::new(Store::open(&dir.path().join("amux-test.db")).unwrap()),
        started: std::time::Instant::now(),
        build_hash: "test".into(),
        auth_token: None,
        reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let app = router(state);

    let (st, _, body) = get(&app, "/api/tools").await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["measured"], false, "no installer run reads as unmeasured, not as no apps: {v}");

    let build = home.join("tools/figcraft/web/abc123def456");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("index.html"), "<html>figcraft</html>").unwrap();
    std::fs::write(build.join("figcraft_bg-1.wasm"), b"\0asm").unwrap();
    std::os::unix::fs::symlink("abc123def456", home.join("tools/figcraft/web/current")).unwrap();
    std::fs::write(home.join("tools/state.json"), json!({"measured": true, "tools": {
        "figcraft": {"label": "FigCraft", "native": [".figcraft"], "also": [".fig"], "web": {"tag": "v1", "sha": "abc"}},
        "deckcraft": {"label": "DeckCraft", "native": [".deckcraft"]}}}).to_string()).unwrap();

    // The installer's record is older than this build: the formats the shipped
    // registry adds are listed and savable without waiting for a sync.
    let (_, _, body) = get(&app, "/api/tools").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    let also = v["tools"].as_array().unwrap().iter().find(|t| t["id"] == "figcraft").unwrap()["also"].clone();
    assert!(also.as_array().unwrap().contains(&json!(".sketch")), "shipped formats join the record: {also}");
    assert_eq!(also.as_array().unwrap().iter().filter(|e| **e == ".fig").count(), 1, "no duplicates: {also}");

    let (_, _, body) = get(&app, "https://mac.example.ts.net:8824/api/tools").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["measured"], true);
    let fig = v["tools"].as_array().unwrap().iter().find(|t| t["id"] == "figcraft").unwrap();
    assert_eq!(fig["web"], true);
    let web_url = fig["web_url"].as_str().expect("an installed browser build has an address").to_string();
    assert!(web_url.starts_with("https://mac.example.ts.net:8825/") && web_url.ends_with("/figcraft/"), "{web_url}");
    assert!(!web_url.starts_with("https://mac.example.ts.net:8824/"), "the dashboard's own origin: {web_url}");
    let deck = v["tools"].as_array().unwrap().iter().find(|t| t["id"] == "deckcraft").unwrap();
    assert_eq!(deck["web"], false);

    // A worker-only tool (registry `files: false`) is listed with files=false so
    // the Craft tab leaves it out; a file editor reads files=true.
    std::fs::create_dir_all(home.join("tools/lib")).unwrap();
    std::fs::write(home.join("tools/lib/registry.json"), json!({"tools": {
        "figcraft": {"repo": "storytold/figcraft", "label": "FigCraft", "native": [".figcraft"]},
        "craft-anything": {"repo": "storytold/craft-anything", "label": "Craft Anything", "native": [], "files": false, "kinds": ["cli"]}}}).to_string()).unwrap();
    let (_, _, body) = get(&app, "/api/tools").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    let by = |id: &str| v["tools"].as_array().unwrap().iter().find(|t| t["id"] == id).cloned().unwrap_or_else(|| panic!("{id} missing: {v}"));
    assert_eq!(by("craft-anything")["files"], false);
    assert_eq!(by("craft-anything")["web"], false);
    assert_eq!(by("figcraft")["files"], true);
    std::fs::remove_file(home.join("tools/lib/registry.json")).unwrap();

    // Beside the dashboard an app could act as the signed-in person, so it is not there.
    let (st, _, body) = get(&app, "/tools/figcraft/index.html").await;
    assert_eq!(st, StatusCode::GONE, "{body}");
    let app_at = web_url.trim_start_matches("https://mac.example.ts.net").split_once('/').map(|(_, p)| format!("/{p}")).unwrap();
    let craft = app_at.trim_end_matches("/figcraft/").to_string();
    let dashboard = app;
    let app = apps_router();
    let on = |host: &str, rest: &str| format!("https://{host}{craft}/{rest}");
    let mac = "mac.example.ts.net:8825";
    let (st, ct, body) = get(&app, &on(mac, "figcraft/index.html")).await;
    assert_eq!((st, body.as_str()), (StatusCode::OK, "<html>figcraft</html>"));
    assert!(ct.starts_with("text/html"));
    let (st, ct, _) = get(&app, &on(mac, "figcraft/figcraft_bg-1.wasm")).await;
    assert_eq!((st, ct.as_str()), (StatusCode::OK, "application/wasm"));
    // The shell and every file carry the policy, and none sets a cookie.
    let (st, _, body) = get(&app, &on(mac, "figcraft/amux-shell.html")).await;
    assert!(st == StatusCode::OK && body.contains("data-app=\"figcraft\"") && body.contains("data-dashboards=\"https://mac.example.ts.net:"), "{body}");
    for f in ["figcraft/index.html", "figcraft/amux-shell.html", "figcraft/amux-shell.js", "figcraft/figcraft_bg-1.wasm", "figcraft/none.js"] {
        let res = app.clone().oneshot(Request::get(on(mac, f)).body(Body::empty()).unwrap()).await.unwrap();
        let csp = res.headers().get("content-security-policy").unwrap_or_else(|| panic!("{f} has no policy")).to_str().unwrap();
        assert!(csp.contains("default-src 'none'") && csp.contains("/figcraft/ data: blob:;"), "{f}: {csp}");
        assert!(res.headers().get("set-cookie").is_none(), "{f} sets a cookie");
    }
    let bads = ["figcraft/../../state.json", "figcraft/%2e%2e/%2e%2e/state.json", "deckcraft/index.html", "Fig/index.html", "a%3B%20script-src%20*/amux-shell.html"].map(|b| on(mac, b));
    for bad in bads.iter().map(String::as_str) {
        let (st, _, body) = get(&app, bad).await;
        assert!(!body.contains("\"tools\""), "{bad} leaked the state file");
        assert!(st != StatusCode::OK || !body.contains("figcraft"), "{bad} -> {st}");
    }

    // An app's program: raw to a browser on this machine, the builder's .br copy
    // to any other, and asked about again unless its name carries its hash.
    let ask = |uri: String, h: Vec<(&'static str, String)>| {
        let app = app.clone();
        async move {
            let mut req = Request::get(uri);
            for (k, v) in h { req = req.header(k, v); }
            let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            let (st, head) = (res.status(), res.headers().clone());
            let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            let get = move |k: &str| head.get(k).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
            (st, get("content-encoding"), get("cache-control"), get("etag"), b)
        }
    };
    let program = vec![b'x'; 600_000];
    std::fs::write(build.join("fig_bg.wasm"), &program).unwrap();
    std::fs::write(build.join("fig_bg.wasm.br"), b"packed").unwrap();
    std::fs::write(build.join("fig-a270a93d6ad3629_bg.wasm"), &program).unwrap();
    let br = || ("accept-encoding", "gzip, br".to_string());
    let (st, enc, cache, etag, b) = ask(on("localhost:8825", "figcraft/fig_bg.wasm"), vec![br()]).await;
    assert_eq!((st, enc.as_str(), cache.as_str()), (StatusCode::OK, "", "no-cache"));
    assert_eq!(b.len(), program.len(), "sent as it is on this machine");
    let (st, _, _, _, b) = ask(on("localhost:8825", "figcraft/fig_bg.wasm"), vec![("if-none-match", etag)]).await;
    assert_eq!((st, b.len()), (StatusCode::NOT_MODIFIED, 0));
    let (_, enc, _, _, b) = ask(on("mac.example.ts.net", "figcraft/fig_bg.wasm"), vec![br()]).await;
    assert_eq!((enc.as_str(), &b[..]), ("br", &b"packed"[..]), "another machine gets the packed copy");
    let (_, enc, cache, _, b) = ask(on("mac.example.ts.net", "figcraft/fig-a270a93d6ad3629_bg.wasm"), vec![br()]).await;
    assert_eq!(enc, "gzip", "with no packed copy the router still compresses for another machine");
    assert!(b.len() < program.len() && cache.contains("immutable"), "{cache}");

    let app = dashboard;
    let doc = dir.path().join("work/design.figcraft");
    std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
    assert_eq!(put(&app, json!({"path": doc, "content_base64": "AAEC"})).await, StatusCode::OK);
    assert_eq!(std::fs::read(&doc).unwrap(), vec![0u8, 1, 2]);
    assert_eq!(put(&app, json!({"path": dir.path().join("work/x.deckcraft"), "content_base64": "AAEC"})).await,
        StatusCode::BAD_REQUEST, "an app whose browser build is not installed adds no writable type");
    // An export (a picture of a design) is a new file, never written over one.
    let png = dir.path().join("work/design.png");
    assert_eq!(put(&app, json!({"path": png, "content_base64": "AAEC"})).await, StatusCode::BAD_REQUEST);
    assert_eq!(put(&app, json!({"path": png, "content_base64": "AAEC", "create_only": true})).await, StatusCode::OK);
    assert_eq!(put(&app, json!({"path": png, "content_base64": "AAED", "create_only": true})).await, StatusCode::CONFLICT);
    assert_eq!(put(&app, json!({"path": dir.path().join("work/run.sh"), "content_base64": "AAEC", "create_only": true})).await,
        StatusCode::BAD_REQUEST, "only pictures, films, sounds, models and documents");

    // A running install says how far it is, and only while it runs. This stand-in
    // installer records one step, then waits to be let go.
    std::fs::write(home.join("tools/lib/registry.json"), json!({"tools": {
        "deckcraft": {"repo": "storytold/deckcraft", "label": "DeckCraft", "native": [".deckcraft"]}}}).to_string()).unwrap();
    std::fs::create_dir_all(home.join("tools/progress")).unwrap();
    let step = home.join("tools/progress/deckcraft.json");
    std::fs::write(&step, json!({"step": "starting"}).to_string()).unwrap();
    std::fs::write(home.join("tools/lib/sync.py"), r#"
import json, os, time
root = os.path.join(os.environ["AMUX_HOME"], "tools")
with open(os.path.join(root, "progress", "tmp"), "w") as f:
    json.dump({"tool": "deckcraft", "step": "downloading", "part": 1, "parts": 2, "bytes": 25, "total": 100}, f)
os.replace(os.path.join(root, "progress", "tmp"), os.path.join(root, "progress", "deckcraft.json"))
end = time.time() + 60
while not os.path.exists(os.path.join(root, "go")) and time.time() < end:
    time.sleep(0.05)
"#).unwrap();
    let deck = || {
        let app = app.clone();
        async move {
            let (_, _, body) = get(&app, "/api/tools").await;
            let v: Value = serde_json::from_str(&body).unwrap();
            v["tools"].as_array().unwrap().iter().find(|t| t["id"] == "deckcraft").cloned().unwrap()
        }
    };
    let d = deck().await;
    assert_eq!((&d["installing"], &d["progress"]), (&json!(false), &Value::Null), "a killed run's last step is not shown");
    let req = Request::post("/api/tools/deckcraft/install").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::ACCEPTED);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut d = deck().await;
    while d["progress"].is_null() && std::time::Instant::now() < until {
        assert_eq!(d["installing"], true, "{d}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        d = deck().await;
    }
    assert_eq!(d["progress"], json!({"step": "downloading", "part": 1, "parts": 2, "bytes": 25, "total": 100}));
    std::fs::write(home.join("tools/go"), "").unwrap();
    while d["installing"] == true && std::time::Instant::now() < until {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        d = deck().await;
    }
    assert_eq!((&d["installing"], &d["progress"]), (&json!(false), &Value::Null), "it ended: {d}");
}
