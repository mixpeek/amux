//! Hourly rollup of each board-on worker's owner requests: moving, waiting
//! and on what, done (owner, 2026-12-25: "if board is enabled a place for it
//! to all be consolidated with a cadence"). Vision A2, A5.
//!
//! A runtime job rather than a shell schedule: the rollup is the server's own
//! derivation (`api::request_status::rollup_worker`, built on the request
//! ledger), so it runs in-process with no script, no token and no curl, and
//! it starts no model turn. The summaries are stored in
//! `~/.amux/request-rollups.json` and served by `GET /api/requests/rollup`.

use super::registry::ids;

const JOB: &str = ids::REQUEST_ROLLUP;

fn env_i64(key: &str, default: i64) -> i64 {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

pub fn spawn(app: crate::api::AppState) -> super::PeriodicTask {
    // Ticks every 10 minutes; each worker is rolled up once its summary is an
    // hour old, so a restart does not wait an hour for the first one.
    super::spawn_periodic(JOB, 600, move || {
        let app = app.clone();
        async move { tick(app).await }
    })
}

async fn tick(app: crate::api::AppState) {
    let every = env_i64("AMUX_REQUEST_ROLLUP_EVERY_S", 3600);
    if every <= 0 {
        return;
    }
    // The first minutes after a start belong to the dashboards reconnecting.
    if app.started.elapsed() < std::time::Duration::from_secs(300) {
        return;
    }
    let t0 = std::time::Instant::now();
    let (considered, written) = crate::api::request_status::rollup_pass(&app, every).await;
    tracing::info!(target: "amux::requests", job = JOB, measured = true, n_considered = considered, written,
        took_ms = t0.elapsed().as_millis() as u64, verdict = "request_rollup_pass", "rolled up board-on workers' requests");
}
