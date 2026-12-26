//! `stream-sweep`: deletes events past their stream's time limit (`api::streams`). Reads never show them, and a
//! write to a stream trims it, so this is for streams nobody writes to any more.

pub fn spawn(state: crate::api::AppState) -> super::PeriodicTask {
    let name = super::registry::ids::STREAM_SWEEP;
    let secs = std::env::var(super::per_job_disable_var(name)).ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|s| *s > 0).unwrap_or(3600);
    super::spawn_periodic(name, secs, move || {
        let state = state.clone();
        async move { crate::api::streams::sweep(&state).await }
    })
}
