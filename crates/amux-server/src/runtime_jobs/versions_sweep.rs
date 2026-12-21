//! `versions-sweep`: daily upkeep of the version store
//! (docs/design/universal-versioning.md). It first thins each asset's history
//! (every version for `AMUX_VERSIONS_KEEP_ALL_DAYS`, then one per day until
//! `AMUX_VERSIONS_KEEP_DAILY_DAYS`, then one per month; defaults in `Retention`;
//! pinned versions and the newest are never pruned), then deletes blobs no version row
//! names and temp files a killed writer left, after a grace period
//! (`AMUX_VERSIONS_ORPHAN_GRACE_S`, default `ORPHAN_GRACE_S`) so a writer between its blob
//! and its row is never raced. Each sweep logs one `verdict=` line with counts
//! and bytes freed; a store that could not be read logs a WARN instead.

/// Daily by default; `AMUX_VERSIONS_SWEEP_SECS=0` disables it.
pub fn spawn() -> super::PeriodicTask {
    let name = super::registry::ids::VERSIONS_SWEEP;
    let secs = std::env::var(super::per_job_disable_var(name))
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(86_400);
    super::spawn_periodic(name, secs, || async {
        let swept = tokio::task::spawn_blocking(|| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            // Older history stores first (read only, idempotent), so their
            // versions are thinned by the same policy as every other.
            crate::api::versions::import_legacy(&crate::api::session_verbs::memory_dir(), &crate::api::pages::root())?;
            crate::api::versions::prune(now, crate::api::versions::Retention::for_actor)?;
            crate::api::versions::sweep_orphans(crate::api::versions::orphan_grace_s())
        })
        .await;
        match swept {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(target: "amux::versions", error = %e, measured = false,
                verdict = "version_sweep_failed", "the version store could not be swept"),
            Err(e) => tracing::warn!(target: "amux::versions", error = %e, measured = false,
                verdict = "version_sweep_failed", "the version sweep task did not finish"),
        }
    })
}
