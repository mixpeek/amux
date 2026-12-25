//! Automatic reviews, read from where they are already kept into the review
//! record (reviews.rs): the land gate's receipts and the vision review's
//! verdicts. The receipt stays the source of the findings; the record keeps
//! the verdict, the version and a pointer.
//!
//! This is the only writer of an `automatic` verdict, and it reads files, so
//! no request can record one. Each source keeps a cursor (`review_imports`),
//! and reading the same thing twice changes nothing. Off:
//! `AMUX_REVIEWS_IMPORT_SECS=0`. Verdicts: reviews_imported,
//! reviews_import_failed.

use super::reviews::{self, Party, Version};
use super::reviews_git as rgit;
use crate::db::SharedStore;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const TICK_SECS: u64 = 60;
/// Receipts read in one pass. The first passes catch up on what is there.
const RECEIPTS: usize = 40;
/// Commits of one land looked at; a land is one commit or a few.
const COMMITS: usize = 60;
const VERDICT_BYTES: u64 = 256 * 1024;

pub fn spawn(store: SharedStore) -> crate::runtime_jobs::PeriodicTask {
    crate::runtime_jobs::spawn_periodic(crate::runtime_jobs::registry::ids::REVIEWS_IMPORT, TICK_SECS, move || {
        let store = store.clone();
        async move {
            run(&store, &crate::config::amux_home()).await;
        }
    })
}

/// One automatic review of one version, ready to store.
#[derive(Debug, Clone)]
pub(crate) struct Auto {
    pub version: Version,
    /// Where git can say whether an earlier commit is another change.
    pub dir: Option<PathBuf>,
    pub reviewer: &'static str,
    pub requester: String,
    pub verdict: &'static str,
    pub reason: String,
    pub findings: Option<i64>,
    pub source: (&'static str, String),
    pub asked: f64,
    pub decided: f64,
}

/// One pass over every source. Returns how many reviews it stored or changed.
pub async fn run(store: &SharedStore, home: &Path) -> usize {
    let mut repos = Repos { home: home.to_path_buf(), dirs: None };
    let mut n = 0;
    let mut sources = vec![("land_gate".to_string(), home.join("land-gate/receipts"))];
    for d in std::fs::read_dir(home.join("vision-review")).into_iter().flatten().flatten() {
        if let (true, Some(name)) = (d.path().join("verdicts.jsonl").is_file(), d.file_name().to_str()) {
            sources.push((format!("vision_review:{name}"), d.path().join("verdicts.jsonl")));
        }
    }
    for (source, path) in sources {
        let key = source.clone();
        let cursor = store.read_async(move |c| Ok(c.query_row("SELECT cursor FROM review_imports WHERE source=?1", [key], |r| r.get::<_, String>(0)).optional()?)).await;
        let cursor = match cursor {
            Ok(c) => c.unwrap_or_default(),
            Err(e) => {
                tracing::warn!(source, error = %e, measured = false, verdict = "reviews_import_failed", "automatic reviews were not read");
                continue;
            }
        };
        let (src, dir_repos) = (source.clone(), repos);
        let read = tokio::task::spawn_blocking(move || {
            let mut r = dir_repos;
            let got = if src == "land_gate" { receipts(&path, &cursor, &mut r) } else { verdicts(&path, &cursor, src.trim_start_matches("vision_review:"), &mut r) };
            (got, r)
        }).await;
        let Ok((batch, back)) = read else { return n };
        repos = back;
        let mut stored = 0;
        let mut failed = false;
        for a in batch.found {
            match store_auto(store, a).await {
                Ok(new) => stored += usize::from(new),
                Err(e) => {
                    failed = true;
                    tracing::warn!(source, error = ?e, measured = false, verdict = "reviews_import_failed", "an automatic review was not recorded; the next pass reads it again");
                    break;
                }
            }
        }
        n += stored;
        if failed {
            continue;
        }
        let (key, considered, left, cursor) = (source.clone(), batch.considered, batch.left, batch.cursor);
        let wrote = reviews::write(store, move |conn| {
            let now = crate::config::now_f64();
            conn.execute("INSERT INTO review_imports (source, cursor, read_at, n, note) VALUES (?1,?2,?3,?4,?5)
                          ON CONFLICT(source) DO UPDATE SET cursor=?2, read_at=?3, n=n+?4, note=?5",
                params![key, cursor, now, considered as i64, if left > 0 { format!("{left} more to read") } else { String::new() }])?;
            Ok(Ok(()))
        }).await;
        match wrote {
            Ok(()) => {
                if considered > 0 {
                    tracing::info!(source, stored, left, measured = true, n_considered = considered, verdict = "reviews_imported", "automatic reviews read into the review record");
                }
            }
            Err(e) => tracing::warn!(source, error = ?e, measured = false, verdict = "reviews_import_failed", "automatic reviews were not recorded; the next pass reads them again"),
        }
    }
    n
}

async fn store_auto(store: &SharedStore, a: Auto) -> Result<bool, reviews::No> {
    let v = a.version.clone();
    let join = store.read_async(move |c| Ok(reviews::earlier(c, &v, crate::config::now_f64())?)).await.ok().flatten();
    let join = match (join, a.dir.clone()) {
        (Some((id, old)), Some(dir)) => {
            let new = a.version.commit.clone();
            let two = old != new && tokio::task::spawn_blocking(move || rgit::is_ancestor(&dir, &old, &new)).await.unwrap_or(false);
            (!two).then_some(id)
        }
        (j, _) => j.map(|(id, _)| id),
    };
    reviews::write(store, move |conn| Ok(Ok(put_auto(conn, &a, join, crate::config::now_f64())?))).await
}

/// Store one automatic review. The same receipt twice is one review; a newer
/// one of the same version changes its verdict and adds to its history.
pub(crate) fn put_auto(conn: &Connection, a: &Auto, join: Option<i64>, now: f64) -> rusqlite::Result<bool> {
    let v = &a.version;
    let change = reviews::put_version(conn, v, join, true, now)?;
    let by = Party::new("automatic", a.reviewer);
    let had: Option<(i64, f64, String, String)> = conn.query_row(
        "SELECT id, COALESCE(decided_at, 0), verdict, reason FROM reviews WHERE repo=?1 AND patch_id=?2 AND exact_id=?3 AND reviewer_kind='automatic' AND reviewer=?4 AND verdict<>'withdrawn'",
        params![v.repo, v.patch_id, v.exact_id, a.reviewer], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
    let id = match had {
        Some((_, at, verdict, reason)) if at >= a.decided || (verdict == a.verdict && reason == a.reason) => return Ok(false),
        Some((id, ..)) => {
            conn.execute("UPDATE reviews SET verdict=?2, reason=?3, findings=?4, decided_at=?5, source_id=?6 WHERE id=?1", params![id, a.verdict, a.reason, a.findings, a.decided, a.source.1])?;
            id
        }
        None => {
            let author = v.authors.first().cloned().unwrap_or_else(|| Party::new("", ""));
            conn.execute(
                "INSERT INTO reviews (change_id, repo, patch_id, exact_id, commit_sha, author_kind, author, requester_kind, requester, reviewer_kind, reviewer, verdict, current, reason, findings, proof, source_kind, source_id, requested_at, first_response_at, decided_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'automatic',?10,?11,(SELECT c.latest_patch_id=?3 AND v.exact_id=?4 FROM review_changes c JOIN review_versions v ON v.repo=?2 AND v.patch_id=?3 WHERE c.id=?1),?12,?13,'receipt',?14,?15,?16,?17,?17)",
                params![change, v.repo, v.patch_id, v.exact_id, v.commit, author.kind, author.name, if a.requester.is_empty() { "" } else { "worker" }, a.requester,
                    a.reviewer, a.verdict, a.reason, a.findings, a.source.0, a.source.1, a.asked, a.decided])?;
            conn.last_insert_rowid()
        }
    };
    reviews::event(conn, id, a.verdict, &by, "receipt", &v.patch_id, &a.reason, a.decided)?;
    Ok(true)
}

/// Repositories on this machine, found through the folders workers run in.
/// Looked up only when there is something new to read.
struct Repos {
    home: PathBuf,
    dirs: Option<Vec<(String, PathBuf)>>,
}

impl Repos {
    fn all(&mut self) -> &[(String, PathBuf)] {
        let home = self.home.clone();
        self.dirs.get_or_insert_with(|| {
            let mut by_name: HashMap<String, PathBuf> = HashMap::new();
            for d in reviews::worker_dirs(&home) {
                if let Ok(name) = rgit::repo_name(&d) {
                    by_name.entry(name).or_insert(d);
                }
            }
            let mut v: Vec<_> = by_name.into_iter().collect();
            // The gate is amux's own, so most receipts are of amux.
            v.sort_by_key(|(n, _)| (!n.ends_with("/amux") && n != "amux", n.clone()));
            v
        })
    }
    fn named(&mut self, name: &str) -> Option<(String, PathBuf)> {
        self.all().iter().find(|(n, _)| n == name || n.rsplit('/').next() == Some(name)).cloned()
    }
    fn holding(&mut self, sha: &str) -> Option<(String, PathBuf)> {
        self.all().iter().find(|(_, d)| rgit::resolve(d, sha).is_ok()).cloned()
    }
}

#[derive(Default)]
struct Batch {
    found: Vec<Auto>,
    cursor: String,
    considered: usize,
    left: usize,
}

fn cut(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(1000).collect()
}

/// What the gate's review leg decided. None: it did not review.
pub(crate) fn gate_verdict(review: &Value) -> Option<(&'static str, String, Option<i64>)> {
    let findings = review["blocking"].as_array().map(|b| b.len() as i64);
    let say = |k: &str| review[k].as_array().into_iter().flatten()
        .filter_map(|f| f.as_str().or_else(|| ["title", "summary", "claim", "why", "message"].iter().find_map(|k| f[*k].as_str()))).collect::<Vec<_>>().join(" ");
    match review["verdict"].as_str()? {
        "review_pass" => Some(("approved", cut(&say("summaries")), findings)),
        "review_blocking" => Some(("changes_requested", cut(&say("blocking")), findings)),
        // It had used its rounds on this change and did not read this version.
        "review_capped" => Some(("declined", "it had used all its rounds on this change and did not read this version".into(), findings)),
        _ => None,
    }
}

/// Receipts written since the cursor (`<mtime ns>|<file>`), oldest first.
fn receipts(dir: &Path, cursor: &str, repos: &mut Repos) -> Batch {
    let after = cursor.split_once('|').and_then(|(t, f)| Some((t.parse::<u128>().ok()?, f.to_string()))).unwrap_or_default();
    let mut files: Vec<(u128, String)> = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| {
        let name = e.file_name().to_str().filter(|n| n.ends_with(".json"))?.to_string();
        let at = e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
        Some((at, name))
    }).filter(|f| *f > after).collect();
    files.sort();
    let mut b = Batch { left: files.len().saturating_sub(RECEIPTS), cursor: cursor.to_string(), ..Default::default() };
    for (at, name) in files.into_iter().take(RECEIPTS) {
        b.considered += 1;
        b.cursor = format!("{at}|{name}");
        let Some(r) = std::fs::read(dir.join(&name)).ok().and_then(|t| serde_json::from_slice::<Value>(&t).ok()) else { continue };
        let Some((verdict, reason, findings)) = gate_verdict(&r["legs"]["review"]) else { continue };
        let decided = r["at"].as_f64().unwrap_or(at as f64 / 1e9);
        let asked = decided - r["secs"].as_f64().unwrap_or(0.0).max(0.0);
        let lane = r["lane"].as_str().unwrap_or("");
        let lane = if super::session_verbs::valid_session_name(lane) { lane.to_string() } else { String::new() };
        let ids: Vec<&str> = r["commit_patch_ids"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        for (version, dir) in receipt_versions(&r, &ids, &lane, decided, repos) {
            b.found.push(Auto { version, dir, reviewer: "land-review", requester: lane.clone(), verdict, reason: reason.clone(), findings,
                source: ("land_receipt", r["patch_id"].as_str().unwrap_or(&name).to_string()), asked, decided });
        }
    }
    b
}

/// The versions a receipt is about: from git where the commits are still
/// here, else its own patch-ids, marked as not checked by git.
fn receipt_versions(r: &Value, ids: &[&str], lane: &str, at: f64, repos: &mut Repos) -> Vec<(Version, Option<PathBuf>)> {
    let (base, head) = (r["base"].as_str().unwrap_or(""), r["head"].as_str().unwrap_or(""));
    let home = repos.holding(head);
    if let Some((repo, dir)) = &home {
        let read = rgit::between(dir, base, head, COMMITS).and_then(|s| rgit::commits(dir, &s));
        let v: Vec<_> = read.unwrap_or_default().iter().filter(|c| ids.contains(&c.patch_id.as_str())).map(|c| (Version::of(repo, c), Some(dir.clone()))).collect();
        if !v.is_empty() {
            return v;
        }
    }
    let Some(repo) = home.map(|h| h.0).or_else(|| repos.all().first().map(|r| r.0.clone())) else { return vec![] };
    let authors = if lane.is_empty() { vec![] } else { vec![Party::worker(lane)] };
    ids.iter().filter(|i| i.len() == 40).map(|i| (Version { repo: repo.clone(), patch_id: i.to_string(), exact_id: String::new(), commit: head.into(), subject: String::new(), authors: authors.clone(), proof: "claimed", at }, None)).collect()
}

/// Verdict lines after the cursor (a byte offset), one review per commit.
fn verdicts(path: &Path, cursor: &str, repo: &str, repos: &mut Repos) -> Batch {
    use std::io::{Read, Seek, SeekFrom};
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    // A file shorter than the cursor was replaced: read it from the start.
    let from = cursor.parse::<u64>().ok().filter(|c| *c <= len).unwrap_or(0);
    let mut b = Batch { cursor: from.to_string(), ..Default::default() };
    if from == len {
        return b;
    }
    let mut buf = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(from))?;
        f.take(VERDICT_BYTES).read_to_end(&mut buf)
    });
    if read.is_err() {
        return b;
    }
    let mut groups: Vec<(String, u64, Vec<Value>)> = Vec::new(); // commit, where its lines end, lines
    let mut at = from;
    for line in buf.split_inclusive(|c| *c == b'\n').filter(|l| l.ends_with(b"\n")) {
        at += line.len() as u64;
        let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
        let Some(sha) = v["commit"].as_str().map(str::to_string) else { continue };
        match groups.last_mut() {
            Some(g) if g.0 == sha => {
                g.1 = at;
                g.2.push(v);
            }
            _ => groups.push((sha, at, vec![v])),
        }
    }
    let time = |v: &Value| v["ts"].as_str().and_then(|t| chrono::DateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%z").ok()).map(|t| t.timestamp() as f64);
    // The last commit's lines may still be on their way.
    let cut_short = at < len || groups.last().and_then(|g| g.2.last()).and_then(time).is_some_and(|t| crate::config::now_f64() - t < 60.0);
    if cut_short && (groups.len() > 1 || at == len) {
        groups.pop();
    }
    let Some(end) = groups.last().map(|g| g.1) else { return b };
    b.cursor = end.to_string();
    b.left = usize::from(end < len);
    b.considered = groups.len();
    let Some((name, dir)) = repos.named(repo) else { return b };
    let mut shas: HashMap<&str, String> = HashMap::new();
    for (sha, ..) in &groups {
        if let Ok(full) = rgit::resolve(&dir, sha) {
            shas.insert(sha, full);
        }
    }
    let all: Vec<String> = shas.values().cloned().collect();
    let known: HashMap<String, rgit::Commit> = rgit::commits(&dir, &all).unwrap_or_default().into_iter().map(|c| (c.sha.clone(), c)).collect();
    for (sha, _, lines) in &groups {
        let Some(c) = shas.get(sha.as_str()).and_then(|f| known.get(f)) else { continue };
        let said = |want: &str| lines.iter().filter(|l| l["verdict"] == want)
            .map(|l| format!("{}: {}", l["invariant"].as_str().unwrap_or("?"), l["reason"].as_str().unwrap_or(""))).collect::<Vec<_>>();
        let (bad, unsure) = (said("violation"), said("unsure"));
        let (verdict, reason) = if !bad.is_empty() { ("changes_requested", bad.join(" ")) } else if said("pass").is_empty() { ("declined", format!("it could not tell. {}", unsure.join(" "))) }
            else if unsure.is_empty() { ("approved", String::new()) } else { ("approved", format!("it could not tell on {}", unsure.join(" "))) };
        let decided = lines.last().and_then(time).unwrap_or(c.at);
        b.found.push(Auto { version: Version::of(&name, c), dir: Some(dir.clone()), reviewer: "vision-review", requester: String::new(), verdict, reason: cut(&reason), findings: Some(bad.len() as i64),
            source: ("vision_review", format!("{repo}:{sha}")), asked: c.at.min(decided), decided });
    }
    b
}
