//! Group membership that expires (owner, 2026-12-08: "make it so i can give
//! an expiring group to a worker, i can say it expires in X").
//!
//! A worker's groups are `CC_TAGS` in its env file, and everything that reads
//! membership (environment layering, messaging reach, board scoping, the
//! groups list) reads that one key. So an expiry is kept beside it, as
//! `CC_TAG_EXPIRES=<group>@<unix seconds>,...`, and taking a group away when
//! its time is up is an ordinary groups edit: this sweep calls the same
//! `config_patch` the Edit groups dialog uses, with the expired groups left
//! out. Nothing reads `CC_TAG_EXPIRES` to decide membership, so no reader can
//! disagree with another about whether a worker is still in a group.
//!
//! Every removal logs `verdict=group_membership_expired` with the worker, the
//! group and when it was due; a removal the patch refused logs
//! `group_membership_expiry_failed` and is retried on the next tick.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::api::AppState;

/// The env key holding each expiring group's deadline.
pub const KEY: &str = "CC_TAG_EXPIRES";

const TICK_SECS: u64 = 60;

static STATE: OnceLock<AppState> = OnceLock::new();

/// `admin@1796800000,ops@1796900000` -> {admin: 1796800000, ops: 1796900000}.
/// An entry that does not parse is dropped (and so never expires anything).
pub fn parse(raw: &str) -> BTreeMap<String, i64> {
    raw.split(',')
        .filter_map(|e| {
            let (g, t) = e.trim().rsplit_once('@')?;
            let g = g.trim();
            (!g.is_empty()).then_some(())?;
            Some((g.to_string(), t.trim().parse::<i64>().ok()?))
        })
        .collect()
}

pub fn render(m: &BTreeMap<String, i64>) -> String {
    m.iter().map(|(g, t)| format!("{g}@{t}")).collect::<Vec<_>>().join(",")
}

/// The groups in `tags` whose deadline has passed at `now`.
pub fn expired(tags: &[String], exp: &BTreeMap<String, i64>, now: i64) -> Vec<String> {
    tags.iter().filter(|g| exp.get(*g).is_some_and(|t| *t <= now)).cloned().collect()
}

/// The expiry map to store after a groups edit: `asked` (group -> deadline,
/// or None for "never") applied over `old`, then trimmed to the groups the
/// worker is still in, so removing a group also forgets its deadline.
pub fn merged(old: &BTreeMap<String, i64>, asked: &BTreeMap<String, Option<i64>>, tags: &[String]) -> BTreeMap<String, i64> {
    let mut out = old.clone();
    for (g, t) in asked {
        match t {
            Some(t) => {
                out.insert(g.clone(), *t);
            }
            None => {
                out.remove(g);
            }
        }
    }
    out.retain(|g, _| tags.iter().any(|t| t == g));
    out
}

/// Read `tag_expires` from a config PATCH body: an object of group to unix
/// seconds (or null for "never"). Anything else is an error the caller turns
/// into a 400, so a misshapen deadline is never stored as "no deadline".
pub fn asked_from(v: &Value) -> Result<BTreeMap<String, Option<i64>>, String> {
    let Some(o) = v.as_object() else {
        return Err(format!("tag_expires must be an object of group to unix seconds (or null); got {v}"));
    };
    let mut out = BTreeMap::new();
    for (g, t) in o {
        let t = match t {
            Value::Null => None,
            Value::Number(n) => Some(n.as_i64().ok_or_else(|| format!("tag_expires.{g} must be whole unix seconds; got {n}"))?),
            other => return Err(format!("tag_expires.{g} must be unix seconds or null; got {other}")),
        };
        out.insert(g.trim().to_string(), t);
    }
    Ok(out)
}

pub fn spawn(state: AppState) -> super::PeriodicTask {
    if STATE.set(state).is_err() {
        tracing::info!(measured = true, n_considered = 1, verdict = "group_expiry_already_started", "group expiry: started twice; the first state is kept");
    }
    super::spawn_periodic(super::registry::ids::GROUP_EXPIRY, TICK_SECS, || async {
        if let Some(st) = STATE.get() {
            sweep(st, chrono::Utc::now().timestamp()).await;
        }
    })
}

/// Take every expired group off its worker, through the same groups edit the
/// dashboard makes. Returns the (worker, group) pairs removed.
pub async fn sweep(state: &AppState, now: i64) -> Vec<(String, String)> {
    let dir = crate::api::session_verbs::sessions_dir();
    sweep_in(&dir, now, |name, kept| {
        let st = state.clone();
        async move {
            crate::api::session_verbs::config_patch(&st, &name, &json!({"tags": kept})).await.status().is_success()
        }
    })
    .await
}

/// [`sweep`] over one sessions directory, with the groups edit passed in, so
/// a test can run the real file walk against a temporary home.
pub async fn sweep_in<F, Fut>(dir: &std::path::Path, now: i64, mut patch: F) -> Vec<(String, String)>
where
    F: FnMut(String, Vec<String>) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    let mut considered = 0usize;
    let mut paths: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.extension().and_then(|x| x.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = p.file_stem().and_then(|s| s.to_str()).map(String::from) else { continue };
        let env = crate::api::session_verbs::EnvFile::load(&p);
        let Some(raw) = env.get(KEY).filter(|r| !r.trim().is_empty()) else { continue };
        considered += 1;
        let exp = parse(raw);
        let tags: Vec<String> = env.get("CC_TAGS").unwrap_or("").split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
        let gone = expired(&tags, &exp, now);
        if gone.is_empty() {
            continue;
        }
        let kept: Vec<String> = tags.iter().filter(|t| !gone.contains(t)).cloned().collect();
        if patch(name.clone(), kept).await {
            for g in gone {
                tracing::info!(worker = %name, group = %g, due = exp.get(&g).copied().unwrap_or(0), measured = true, n_considered = 1,
                    verdict = "group_membership_expired", "group expiry: {name} left group {g}; its membership was set to expire");
                removed.push((name.clone(), g));
            }
        } else {
            tracing::warn!(worker = %name, groups = %gone.join(","), measured = true, n_considered = 1,
                verdict = "group_membership_expiry_failed", "group expiry: could not take {name} out of an expired group; retrying next tick");
        }
    }
    if considered > 0 {
        tracing::debug!(measured = true, n_considered = considered, removed = removed.len(), verdict = "group_expiry_swept", "group expiry: workers with expiring groups checked");
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_and_render_round_trip_and_skip_garbage() {
        let m = parse("admin@100, ops@200,bad,@5,x@notanumber");
        assert_eq!(m.len(), 2);
        assert_eq!(m["admin"], 100);
        assert_eq!(render(&m), "admin@100,ops@200");
    }

    #[test]
    fn only_groups_past_their_deadline_expire() {
        let m = parse("admin@100,ops@300");
        assert_eq!(expired(&tags(&["admin", "ops", "customers"]), &m, 200), vec!["admin".to_string()]);
        assert_eq!(expired(&tags(&["admin"]), &m, 99), Vec::<String>::new());
        assert_eq!(expired(&tags(&["admin"]), &m, 100), vec!["admin".to_string()], "due at exactly the deadline");
    }

    #[test]
    fn an_edit_sets_clears_and_forgets_deadlines() {
        let old = parse("admin@100,ops@300");
        let mut asked = BTreeMap::new();
        asked.insert("customers".to_string(), Some(500));
        asked.insert("ops".to_string(), None);
        let m = merged(&old, &asked, &tags(&["ops", "customers"]));
        assert_eq!(render(&m), "customers@500", "ops cleared to never, admin forgotten when the worker left it");
    }

    #[tokio::test]
    async fn the_sweep_patches_only_workers_with_a_group_past_due_and_retries_a_refusal() {
        let home = tempfile::tempdir().unwrap();
        let d = home.path();
        std::fs::write(d.join("due.env"), "CC_TAGS=\"keep,temp\"\nCC_TAG_EXPIRES=\"temp@100\"\n").unwrap();
        std::fs::write(d.join("later.env"), "CC_TAGS=\"keep,temp\"\nCC_TAG_EXPIRES=\"temp@900\"\n").unwrap();
        std::fs::write(d.join("plain.env"), "CC_TAGS=\"keep\"\n").unwrap();
        std::fs::write(d.join("refused.env"), "CC_TAGS=\"a,b\"\nCC_TAG_EXPIRES=\"a@50,b@60\"\n").unwrap();
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let c = calls.clone();
        let removed = sweep_in(d, 200, move |name, kept| {
            c.lock().unwrap().push((name.clone(), kept));
            async move { name != "refused" }
        })
        .await;
        assert_eq!(
            *calls.lock().unwrap(),
            vec![("due".to_string(), tags(&["keep"])), ("refused".to_string(), Vec::<String>::new())],
            "only workers with a group past due are edited, keeping their other groups"
        );
        assert_eq!(removed, vec![("due".to_string(), "temp".to_string())], "a refused edit removes nothing");
    }

    #[test]
    fn a_misshapen_deadline_is_refused() {
        assert!(asked_from(&json!({"admin": "tomorrow"})).is_err());
        assert!(asked_from(&json!(["admin"])).is_err());
        assert_eq!(asked_from(&json!({"admin": null, "ops": 7})).unwrap().get("ops"), Some(&Some(7)));
    }
}
