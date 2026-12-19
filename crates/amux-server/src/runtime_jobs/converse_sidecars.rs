//! `converse-sidecars`: ends the sidecars of a Converse call nobody ended (a closed page, a crashed
//! phone). The work list is on disk (`api::converse_session`), so a restart changes nothing.

/// Every minute; `AMUX_CONVERSE_SIDECARS_SECS=0` disables it.
pub fn spawn() -> super::PeriodicTask {
    let name = super::registry::ids::CONVERSE_SIDECARS;
    let secs = std::env::var(super::per_job_disable_var(name))
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(60);
    super::spawn_periodic(name, secs, || async {
        crate::api::converse_session::sweep().await;
    })
}
