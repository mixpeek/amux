//! Reviews by workers and people, on the changes the Pipelines page lists.
//!
//! The record is api/reviews.rs and this only reads it. A row is matched by its patch-id first,
//! which a rebase keeps, then by its commit; a review of an earlier version of the same change
//! comes with it and never reads as one of the version shown.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::{json, Value};

use super::pipelines_data::{self as data, Repo, Workers};
use super::reviews::{self, Found, Review, Sees};
use super::AppState;

/// One review as a row carries it. `shown` is the version the row shows.
fn on_row(r: &Review, shown: &str, workers: &Workers) -> Value {
    let name = |p: &reviews::Party| if p.kind == "worker" { workers.current(&p.name).to_string() } else { p.name.clone() };
    // The record's own word that a version is out of date counts for the version it calls the
    // latest: the same patch with other spaces in it is another program (docs/design/reviews.md).
    let current = r.patch_id == shown && (r.current || r.latest != shown);
    let text = |s: &str| if s.is_empty() { Value::Null } else { json!(s) };
    json!({
        "id": format!("REV-{}", r.id), "reviewer": {"kind": r.reviewer.kind, "name": name(&r.reviewer)}, "verdict": r.verdict, "version": r.patch_id, "current": current,
        "proven": r.version_proof == "git", "asked_by": if r.requester.name.is_empty() { Value::Null } else { json!(name(&r.requester)) },
        "asked_at": r.requested_at as i64, "at": r.decided_at.map(|t| t as i64), "waited_s": r.decided_at.map(|t| (t - r.requested_at).max(0.0) as i64),
        "findings": r.findings, "why": text(&r.why), "reason": text(&r.reason),
        "source": if r.source.0.is_empty() { Value::Null } else { json!({"kind": r.source.0, "id": r.source.1}) },
    })
}

/// The versions a row can be known by, the surest first.
fn keys(row: &Value, patch: Option<String>) -> Vec<String> {
    patch.into_iter().chain(["patch_id", "sha"].iter().filter_map(|k| row[*k].as_str().map(str::to_string))).filter(|k| k.len() >= 20).collect()
}

fn put(rows: &mut [Value], found: &Found, workers: &Workers, patch_of: &dyn Fn(&str) -> Option<String>) {
    for row in rows {
        let ids = keys(row, row["sha"].as_str().and_then(patch_of));
        let repo = row["repo"].as_str();
        let hit = ids.iter().find_map(|k| found.changes.get(k)?.iter().find(|c| repo.is_none_or(|r| r == c.repo)));
        // A version the record has not seen, by a row that can say which version it is.
        row["reviews_recorded"] = json!(!ids.is_empty());
        if ids.is_empty() {
            row["reviews_why"] = json!("this row does not name its commit yet");
        }
        let Some(hit) = hit else { continue };
        if let Some(all) = row["reviews"].as_array_mut() {
            all.extend(found.reviews.iter().filter(|r| r.change == hit.change).map(|r| on_row(r, &hit.patch_id, workers)));
        }
    }
}

/// Add every review of these rows' changes that `sees` may read. Err says why there are none.
pub(crate) async fn join(state: &AppState, sees: Sees, rows: &mut [Value], repos: &[Arc<Repo>], workers: &Workers) -> Result<(), String> {
    let asked = state.store.read_async(|c| Ok(reviews::any_asked(c)?)).await.map_err(|e| e.to_string())?;
    // A land in flight after a rebase has a commit the record never saw, so its patch is read;
    // only when there is a review it could match.
    if asked {
        let want: Vec<(String, String)> = rows.iter().filter(|r| r["landed_at"].is_null()).filter_map(|r| {
            let sha = r["sha"].as_str().filter(|s| s.len() == 40 && data::patch_of(s).is_none())?;
            let dir = r["dir"].as_str().filter(|d| d.starts_with('/')).map(str::to_string).or_else(|| repos.iter().find(|x| r["repo"] == json!(x.name)).map(|x| x.git_dir.clone()))?;
            Some((dir, sha.to_string()))
        }).take(24).collect();
        futures::future::join_all(want.into_iter().map(|(dir, sha)| tokio::task::spawn_blocking(move || data::learn_patch(&dir, &sha)))).await;
    }
    let ids: BTreeSet<String> = rows.iter().flat_map(|r| keys(r, r["sha"].as_str().and_then(data::patch_of))).collect();
    let ids: Vec<String> = ids.into_iter().collect();
    let found = state.store.read_async(move |c| reviews::of_changes(c, &sees, &ids)).await.map_err(|e| e.to_string())?;
    put(rows, &found, workers, &data::patch_of);
    Ok(())
}

/// Reviews asked for and not answered, by who owes them: people first, then the longest wait.
pub(crate) fn owed(open: &[Review], wants: &dyn Fn(&Review) -> bool, workers: &Workers, now: i64) -> Value {
    let mut by: BTreeMap<(bool, String), Vec<&Review>> = BTreeMap::new();
    for r in open.iter().filter(|r| wants(r)) {
        let person = r.reviewer.kind == "person";
        by.entry((!person, if person { r.reviewer.name.clone() } else { workers.current(&r.reviewer.name).to_string() })).or_default().push(r);
    }
    let mut rows: Vec<(bool, i64, Value)> = by.into_iter().map(|((worker, name), mut v)| {
        v.sort_by(|a, b| a.requested_at.total_cmp(&b.requested_at));
        let oldest = (now - v.first().map_or(now, |r| r.requested_at as i64)).max(0);
        (worker, -oldest, json!({
            "kind": if worker { "worker" } else { "person" }, "name": name, "count": v.len(), "oldest_s": oldest,
            "reviews": v.iter().take(5).map(|r| json!({"id": format!("REV-{}", r.id), "subject": r.subject, "repo": r.repo, "asked_at": r.requested_at as i64})).collect::<Vec<_>>(),
        }))
    }).collect();
    rows.sort_by_key(|r| (r.0, r.1));
    json!(rows.into_iter().map(|r| r.2).collect::<Vec<_>>())
}

/// Who reviewed what, for the search index, which every viewer shares: the name by patch-id and
/// by commit. Reviews an isolated worker takes part in stay out of it.
pub(crate) async fn names(state: &AppState) -> anyhow::Result<HashMap<String, BTreeSet<String>>> {
    state.store.read_async(|c| {
        let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
        for r in reviews::by_somebody(c, &reviews::shared())? {
            for k in [r.patch_id, r.commit] {
                out.entry(k).or_default().insert(r.reviewer.name.clone());
            }
        }
        Ok(out)
    }).await
}

#[cfg(test)]
mod tests {
    use super::super::reviews::{InChange, Party};
    use super::*;

    fn review(id: i64, patch: &str, latest: &str, current: bool, verdict: &str) -> Review {
        Review {
            id, change: 7, repo: "o/r".into(), patch_id: patch.into(), latest: latest.into(), current, verdict: verdict.into(), version_proof: "git".into(),
            reviewer: Party::new("worker", "sec-old"), requester: Party::new("worker", "ann"), requested_at: 1000.0, decided_at: (verdict != "requested").then_some(1600.0), ..Default::default()
        }
    }

    #[test]
    fn a_review_counts_for_the_version_shown_and_no_other() {
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let workers = Workers { renamed: [("sec-old".to_string(), "sec".to_string())].into(), ..Default::default() };
        let found = Found {
            changes: [(new.clone(), vec![InChange { repo: "o/r".into(), change: 7, patch_id: new.clone() }])].into(),
            reviews: vec![review(1, &old, &new, false, "approved"), review(2, &new, &new, true, "requested"), review(3, &new, &new, false, "approved")],
        };
        let mut rows = [
            json!({"sha": "c".repeat(40), "repo": "o/r", "reviews": [{"verdict": "approved", "reviewer": {"name": "amux review"}}]}),
            json!({"sha": "c".repeat(40), "repo": "o/other", "reviews": []}),
            json!({"sha": Value::Null, "repo": "o/r", "reviews": []}),
        ];
        put(&mut rows, &found, &workers, &|_| Some(new.clone()));
        let got: Vec<(Value, Value, Value)> = rows[0]["reviews"].as_array().unwrap()[1..].iter().map(|v| (v["reviewer"]["name"].clone(), v["verdict"].clone(), v["current"].clone())).collect();
        assert_eq!(got, [
            (json!("sec"), json!("approved"), json!(false)), // an older version
            (json!("sec"), json!("requested"), json!(true)),
            (json!("sec"), json!("approved"), json!(false)), // the same patch with other spaces
        ]);
        assert_eq!(rows[1]["reviews"], json!([]), "the same patch in another repository is another change");
        assert_eq!((&rows[1]["reviews_recorded"], &rows[2]["reviews_recorded"]), (&json!(true), &json!(false)));
        assert!(rows[2]["reviews_why"].is_string());
    }

    #[test]
    fn who_owes_a_review_is_people_first_then_the_longest_wait() {
        let mut a = review(1, "p", "p", true, "requested");
        a.reviewer = Party::new("worker", "slow");
        let mut b = review(2, "p", "p", true, "requested");
        (b.reviewer, b.requested_at) = (Party::new("worker", "quick"), 5000.0);
        let mut c = review(3, "p", "p", true, "requested");
        (c.reviewer, c.requested_at) = (Party::new("person", "owner"), 6000.0);
        let v = owed(&[b, a, c], &|_| true, &Workers::default(), 7000);
        let read: Vec<(&str, i64)> = v.as_array().unwrap().iter().map(|r| (r["name"].as_str().unwrap(), r["oldest_s"].as_i64().unwrap())).collect();
        assert_eq!(read, [("owner", 1000), ("slow", 6000), ("quick", 2000)]);
    }
}
