//! The last good answer, at once (owner's preview, 2026-12-25: the page took 12 to 35 s while the
//! Mac's disk was busy).
//!
//! A question asked before is answered from its last answer when a new one does not come within
//! `AMUX_PIPELINES_WAIT_MS` (600 by default). The new one goes on behind it, one at a time per
//! question, and every answer says how old it is (`age_s`) and whether a newer one is on its way
//! (`refreshing`). The unfiltered lists are kept on disk too, so a restart has them.
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const MOST: usize = 96;

#[derive(Default)]
struct Slot {
    kept: Mutex<Option<(f64, Arc<Value>)>>,
    run: tokio::sync::Mutex<()>,
}

type Slots = HashMap<String, (Instant, Arc<Slot>)>;
static SLOTS: LazyLock<Mutex<Slots>> = LazyLock::new(Default::default);

fn millis(var: &str, or: u64) -> Duration {
    Duration::from_millis(std::env::var(var).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(or))
}

fn file(home: &Path, key: &str) -> PathBuf {
    let sum = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    home.join("pipelines").join(format!("last-{sum:016x}.json"))
}

/// An answer nobody has asked for again in 30 days goes, so the folder holds what is in use.
fn drop_old(dir: &Path) {
    let old = |e: &std::fs::DirEntry| e.metadata().ok().and_then(|m| m.modified().ok()?.elapsed().ok()).is_some_and(|a| a > Duration::from_secs(30 * 86400));
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("last-") && old(e)) {
        if let Err(error) = std::fs::remove_file(e.path()) {
            tracing::warn!(file = %e.path().display(), %error, measured = true, n_considered = 1, verdict = "pipelines_snapshot_left", "an old Pipelines answer could not be removed");
        }
    }
}

fn slot(home: &Path, key: &str, on_disk: bool) -> Arc<Slot> {
    let id = format!("{}|{key}", home.display());
    let Ok(mut all) = SLOTS.lock() else { return Arc::default() };
    if let Some((used, s)) = all.get_mut(&id) {
        *used = Instant::now();
        return s.clone();
    }
    if all.len() >= MOST {
        if let Some(oldest) = all.iter().min_by_key(|(_, (used, _))| *used).map(|(k, _)| k.clone()) {
            all.remove(&oldest);
        }
    }
    let s = Arc::new(Slot::default());
    if on_disk {
        // The key is in the file: two keys with one hash never answer for each other.
        let old = std::fs::read_to_string(file(home, key)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v["key"] == json!(key));
        if let (Some(mut v), Ok(mut k)) = (old, s.kept.lock()) {
            *k = v["at"].as_f64().map(|at| (at, Arc::new(v["answer"].take())));
        }
    }
    all.insert(id, (Instant::now(), s.clone()));
    s
}

/// Forget every answer, after a write that changes them.
pub(crate) fn clear() {
    if let Ok(mut all) = SLOTS.lock() {
        all.clear();
    }
}

fn dated(at: f64, v: &Value, refreshing: bool) -> Value {
    let mut v = v.clone();
    v["age_s"] = json!((crate::config::now_f64() - at).max(0.0) as i64);
    v["refreshing"] = json!(refreshing);
    v
}

/// Answer `key` with what `make` gives, or with the last answer when that is slow or fails.
pub(crate) async fn answer<F, E>(home: &Path, key: String, on_disk: bool, make: F) -> Result<Value, E>
where
    F: Future<Output = Result<Value, E>> + Send + 'static,
    E: Send + 'static,
{
    answer_within(home, key, on_disk, millis("AMUX_PIPELINES_WAIT_MS", 600), make).await
}

async fn answer_within<F, E>(home: &Path, key: String, on_disk: bool, most: Duration, make: F) -> Result<Value, E>
where
    F: Future<Output = Result<Value, E>> + Send + 'static,
    E: Send + 'static,
{
    let s = slot(home, &key, on_disk);
    let last = |s: &Slot| s.kept.lock().ok().and_then(|k| k.clone());
    let asked = crate::config::now_f64();
    // Two readers a moment apart get one read.
    let fresh = millis("AMUX_PIPELINES_FRESH_MS", 2000);
    if let Some((at, v)) = last(&s).filter(|(at, _)| asked - at < fresh.as_secs_f64()) {
        return Ok(dated(at, &v, false));
    }
    let old = last(&s);
    // One read at a time for a question. A second reader takes the last answer, or waits for the first.
    if let (Some((at, v)), Err(_)) = (&old, s.run.try_lock()) {
        return Ok(dated(*at, v, true));
    }
    let (home, s2) = (home.to_path_buf(), s.clone());
    let task = tokio::spawn(async move {
        let _one = s2.run.lock().await;
        if let Some((at, v)) = s2.kept.lock().ok().and_then(|k| k.clone()).filter(|(at, _)| *at >= asked) {
            return Ok(dated(at, &v, false));
        }
        let began = crate::config::now_f64();
        let v = Arc::new(make.await?);
        if let Ok(mut k) = s2.kept.lock() {
            *k = Some((began, v.clone()));
        }
        if on_disk {
            let (v, key) = (v.clone(), key.clone());
            tokio::task::spawn_blocking(move || {
                let f = file(&home, &key);
                let tmp = f.with_extension("tmp");
                let wrote = std::fs::create_dir_all(home.join("pipelines")).and_then(|()| std::fs::write(&tmp, json!({"key": key, "at": began, "answer": *v}).to_string())).and_then(|()| std::fs::rename(&tmp, &f));
                drop_old(&home.join("pipelines"));
                if let Err(e) = wrote {
                    tracing::warn!(error = %e, measured = false, n_considered = 1, verdict = "pipelines_snapshot_unkept", "the last Pipelines answer was not kept for after a restart");
                }
            });
        }
        Ok(dated(began, &v, false))
    });
    let Some((at, v)) = old else {
        // Never asked before: there is nothing older to give.
        return match task.await {
            Ok(r) => r,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        };
    };
    match tokio::time::timeout(most, task).await {
        Ok(Ok(Ok(new))) => Ok(new),
        Ok(_) => {
            tracing::warn!(measured = false, n_considered = 1, verdict = "pipelines_answer_failed", "a new answer failed, so the last good one was given");
            Ok(dated(at, &v, false))
        }
        Err(_) => {
            tracing::debug!(age_s = (asked - at) as i64, measured = true, n_considered = 1, verdict = "pipelines_answered_from_snapshot", "the last answer was given while a new one is read");
            Ok(dated(at, &v, true))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ask(home: &Path, key: &str, most: u64, takes: u64, n: Result<i64, ()>) -> Result<Value, ()> {
        answer_within(home, key.into(), true, Duration::from_millis(most), async move {
            tokio::time::sleep(Duration::from_millis(takes)).await;
            n.map(|n| json!({"n": n}))
        }).await
    }
    fn age(home: &Path, key: &str, by: f64) {
        let s = slot(home, key, true);
        let mut k = s.kept.lock().expect("slot");
        if let Some((at, _)) = k.as_mut() {
            *at -= by;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_read_answers_with_the_last_one_and_its_age() {
        let home = tempfile::tempdir().expect("tempdir");
        let h = home.path();
        let first = ask(h, "slow", 20, 60, Ok(1)).await.expect("the first ask waits, having nothing older");
        assert_eq!((first["n"].clone(), first["refreshing"].clone()), (json!(1), json!(false)));
        age(h, "slow", 90.0);
        let old = ask(h, "slow", 20, 400, Ok(2)).await.expect("answered");
        assert_eq!((old["n"].clone(), old["refreshing"].clone()), (json!(1), json!(true)));
        assert!(old["age_s"].as_i64().is_some_and(|a| a >= 90), "{old}");
        let busy = ask(h, "slow", 5000, 0, Ok(9)).await.expect("answered");
        assert_eq!(busy["n"], json!(1), "a second reader does not start a second read");
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(ask(h, "slow", 20, 400, Ok(3)).await.expect("answered")["n"], json!(2), "the read went on behind the answer");
        age(h, "slow", 90.0);
        assert_eq!(ask(h, "slow", 5000, 0, Ok(4)).await.expect("answered")["n"], json!(4), "a quick read is always the new one");
        age(h, "slow", 90.0);
        assert_eq!(ask(h, "slow", 5000, 0, Err(())).await.expect("answered")["n"], json!(4), "a failed read keeps the last good answer");
        assert!(ask(h, "never", 20, 0, Err(())).await.is_err(), "with nothing to fall back on, the failure is said");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_answer_outlives_a_restart() {
        let home = tempfile::tempdir().expect("tempdir");
        let h = home.path();
        ask(h, "kept", 5000, 0, Ok(7)).await.expect("answered");
        for _ in 0..100 {
            if file(h, "kept").is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if let Ok(mut all) = SLOTS.lock() {
            all.retain(|k, _| !k.ends_with("|kept"));
        }
        age(h, "kept", 90.0);
        assert_eq!(ask(h, "kept", 10, 500, Ok(8)).await.expect("answered")["n"], json!(7));
    }
}
