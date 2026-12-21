//! `POST /api/git/staged-guard` — the shared-checkout staged-state guard.
//!
//! # Invariant comments in this file must be PINNED, not narrated
//!
//! A 2026-08-21 mutation sweep (amux-frustrations, AF-127 follow-up) found
//! four protection-losing invariants here that were correct, deliberate,
//! explained in a comment — and held by nothing: forcing each passed all
//! 1171 tests. This file's comments are good enough to convince a reader an
//! invariant is enforced, which is exactly when nothing goes red. The rule,
//! deliberately NARROW so it stays true: a comment stating an invariant
//! whose violation LOSES PROTECTION (blocks stop firing, records outlive
//! their window, the newest observation gets dropped) must have a test that
//! fails when the enforcing line is removed — mutation-check it before
//! trusting it. Noise-adding invariants are exempt; a rule covering
//! everything becomes a chore and then a lie.
//!
//! # Why this file exists at all
//!
//! The endpoint is called by `.git/hooks/amux-staged-guard`, a script the
//! Python server generated per work_dir and which is therefore **installed on
//! machines and checkouts this repo cannot see**. Python is retired; the
//! generator went with it; the hooks did not. So the contract below is not a
//! design — it is a transcription of what the installed clients already speak,
//! recovered from `git show 792ce1f^:amux-server.py` (`_staged_guard_check`
//! py:19400, `_staged_guard_window` py:19187, route py:71813) and from the
//! generated hook on disk. **The server adapts to the hooks, never the
//! reverse.**
//!
//! Between the rust cutover and this file, `POST /api/git/staged-guard`
//! answered 405 — 1,147 times an hour — and the hook's `except Exception:
//! return 0  # fail open` swallowed every one of them. The guard printed
//! nothing and exited 0 on every commit, fleet-wide, which is precisely the
//! silent-permissiveness failure it exists to prevent (it was already
//! silently skipped once before, AC-261). That is the reason this module
//! reports `undecided` / `degraded` instead of quietly returning an empty
//! verdict: an empty `foreign` list and "I could not see half the fleet" are
//! the same bytes on the wire, and the hook cannot tell them apart unless the
//! server says so (ethos rule 4).
//!
//! # Request (from the hook)
//!
//! ```json
//! {"session": "<name>", "dir": "<git toplevel>", "paths": ["<repo-relative>"],
//!  "op": "commit", "guard_version": 2}
//! ```
//! plus `X-Amux-Session` (or `X-Amux-Worker`). The **header wins** over
//! `body.session`: provenance is the server-verified origin, never body text
//! (AMUX-1768). `op` and `guard_version` are optional — old hooks send
//! neither.
//!
//! # Response (what the installed hooks read)
//!
//! ```json
//! {"ok": true, "classified_paths": ["<repo-relative>"],
//!  "foreign":   [{"path","owner","age_secs","provenance","has_unstaged_changes","why"}],
//!  "shared":    [{"path","owner","peer","age_secs","has_unstaged_changes"}],
//!  "unclaimed": [{"path","has_unstaged_changes"}],
//!  "observations": [{"path","mine_age_secs","observers","provenance","establishes_ownership","why"}],
//!  "cotenants": ["<session>"], "window_secs": 21600}
//! ```
//! Every key is present on EVERY return path, including the disabled and
//! no-cotenant short circuits — python's own comment on that: a caller that
//! reads `d["shared"]` should get `[]`, not `None`. `foreign` non-empty means
//! the hook exits 1 and the commit is blocked.
//!
//! Fields this server ADDS (old hooks ignore them; the v2 hook prints them):
//! `undecided` + `reason` (no verdict was computable — do not read the empty
//! lists as "all clear"), `degraded` (a verdict was computed but may
//! UNDER-report, with the reasons), and `hook_outdated` (the caller sent no
//! `guard_version`, so it is a pre-rust hook that swallows server errors).
//!
//! # The classification, verbatim from python
//!
//! Attribution comes from each session's own JSONL transcript, not from git
//! state — git state is exactly what is ambiguous when N agents share one
//! index (AMUX-1730). Sessions are paired by **git repo root**, not by CC_DIR
//! string (AMUX-2337: in a monorepo those differ, and pairing by string left
//! 23 of 36 lanes invisible to the guard while it returned 200).
//!
//! - `foreign`  — a peer's first-hand write, no first-hand write of yours:
//!   BLOCKED. Also fires when you have no record of the path at all.
//! - `shared`   — you edited it too (or it is yours with unstaged changes):
//!   warned, never blocked. Blocking would deadlock a genuinely shared file.
//! - `unclaimed` — staged, and NO session has an edit record inside the
//!   window: warned. Not blockable (no owner to defer to) but silence here is
//!   what let 762e06e sweep a peer's staged work.
//!
//! # A CLAIM DOES NOT EXIST UNTIL THE COMMAND THAT MADE IT FINISHES
//!
//! Measured 2026-08-30, and worth stating here because it cost two wrong
//! diagnoses (AMUX-3904, AMUX-3905) before anyone tested it. Claude Code writes
//! a Bash `tool_use` block to the transcript when the command COMPLETES, not
//! when it starts. Every claim this module derives from Bash is read out of that
//! transcript, so a session that writes a file and then asks the guard about it
//! INSIDE THE SAME COMMAND is asking about a write whose record does not exist
//! yet, and correctly gets `unclaimed`.
//!
//! The probe that shows it, and the reason a reader will otherwise blame the
//! 30-second `EDIT_CACHE_TTL`:
//!
//! ```text
//! cmd A: write + stage + staged-guard -> unclaimed;  transcript -> 0 records
//! cmd B: transcript -> 1 record   AND   staged-guard -> claimed   (same instant)
//! ```
//!
//! Cache staleness would have shown the record PRESENT while the verdict still
//! said unclaimed. It does not; the verdict flips exactly when the record lands.
//!
//! THIS IS FAIL-SAFE IN THE FLOW THAT MATTERS, which is why it is documented
//! rather than fixed. A peer commits in THEIR command, after your writing
//! command ended, so your record is there by then. The only party whose record
//! can be missing is the COMMITTER, about their own in-flight command — and a
//! missing committer record makes `committer_fresher` false, which routes the
//! path to `foreign` and BLOCKS. The lag errs toward refusing a commit, never
//! toward sweeping one.
//!
//! What it DOES break is a self-query used as a probe. If you are testing this
//! module by hand, put the write and the question in separate commands, or you
//! will measure the command boundary and think you found a bug.

use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::session_verbs::{
    all_session_workdirs, iter_jsonl_tail, session_jsonl_path, session_work_dir,
};

/// py:19187 `_staged_guard_window` — floor 600s, default 6h.
const WINDOW_DEFAULT: f64 = 21600.0;
const WINDOW_FLOOR: f64 = 600.0;
/// AF-27: a self-edit counts as "strictly fresher" than a peer's only if it beats
/// it by MORE than this. NOT a tuning knob (ethos would object to one) — it is the
/// UNIT CONVERSION between the two clocks being compared: the committer's inferred
/// ts is a file MTIME (disk), the peer's is a transcript ts (process wall-clock),
/// and below the skew between them the ordering carries no information. Confirmed
/// by amux-frustrations' forensic: the AF-27 verdicts were bimodal — one coincident
/// near-tie at 0.2s (which flips sign across the two clocks — a coin toss) and five
/// real wins at 3462-14331s. Set at the skew floor: comfortably above sub-second
/// noise, three orders of magnitude below the real gap, so it blocks the near-tie
/// (762e06e reopens otherwise) without touching a genuine win.
const RECENCY_SKEW_MARGIN_S: f64 = 5.0;
/// py `_SHELL_WRITE_SLACK` — how far a file's mtime may sit from a Bash
/// command's timestamp and still count as that command's write.
const SHELL_WRITE_SLACK_DEFAULT: f64 = 180.0;
/// py `_iter_jsonl_tail(jf, max_bytes=4_000_000)`.
const JSONL_TAIL_BYTES: u64 = 4_000_000;
/// py `_edit_paths_cache` — 30s per (session, window, provenance).
const EDIT_CACHE_TTL: f64 = 30.0;
/// py `rel_paths[:2000]`. Truncation is REPORTED (see `degraded`): a silently
/// dropped path is an unguarded path.
const MAX_PATHS: usize = 2000;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// True the first time a notification key is seen in the last hour.
///
/// In-memory ON PURPOSE, with the cost named rather than hidden: this process
/// re-execs whenever the builder installs a new binary, so a restart forgets
/// and an owner may get one duplicate notice. That is the right trade here —
/// the failure this dedupes is spam from a retried pre-commit hook, and the
/// failure a persistent store would prevent is one extra message. Compare
/// ethos D1, where in-memory state silently DISABLED an optimisation; here the
/// worst case is a message arriving twice, which is self-evident to the reader.
pub fn notify_once(key: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static SEEN: std::sync::OnceLock<Mutex<HashMap<String, f64>>> = std::sync::OnceLock::new();
    let m = SEEN.get_or_init(|| Mutex::new(HashMap::new()));
    let now = now_epoch();
    let Ok(mut g) = m.lock() else { return true };
    g.retain(|_, t| now - *t < 3600.0);
    if g.contains_key(key) {
        return false;
    }
    g.insert(key.to_string(), now);
    true
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

use crate::config::env_f64;

fn window_secs() -> f64 {
    env_f64("AMUX_STAGED_GUARD_WINDOW_SECS", WINDOW_DEFAULT).max(WINDOW_FLOOR)
}

fn guard_enabled() -> bool {
    !matches!(
        std::env::var("AMUX_STAGED_GUARD")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// `os.path.realpath` semantics: resolve symlinks, but NEVER require the path
/// to exist. `Path::canonicalize` requires existence, and a staged path that
/// no longer exists is not an edge case here — it is a staged DELETION, one of
/// the two sweeps that happened on this checkout tonight. Falling back to the
/// unresolved string would key deletions under a different realpath than the
/// transcript's, so a peer's deletion would classify as `unclaimed` instead of
/// `foreign`: the guard would go quiet on exactly the case it was reported for.
fn realpath(p: &Path) -> String {
    if let Ok(c) = p.canonicalize() {
        return c.to_string_lossy().into_owned();
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    while let Some(parent) = cur.parent().map(Path::to_path_buf) {
        let Some(fname) = cur.file_name().map(|f| f.to_os_string()) else {
            break;
        };
        tail.push(fname);
        if let Ok(c) = parent.canonicalize() {
            let mut out = c;
            for seg in tail.iter().rev() {
                out.push(seg);
            }
            return out.to_string_lossy().into_owned();
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        cur = parent;
    }
    p.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// git
// ---------------------------------------------------------------------------

async fn git_out(dir: &str, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    // Without this, a fired GIT_TIMEOUT drops the future and leaves the child
    // neither killed nor reaped — a zombie per timeout. Measured 2026-08-29: 97
    // zombies parented to amux-server-rs, accumulated in bursts over 15 hours.
    // git runs constantly here (a shared checkout, ~50 lanes), so this site is
    // the highest-frequency one that was missing it (DESKT-30).
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(GIT_TIMEOUT, crate::spawn_guard::output(&mut cmd))
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Has `owner` already COMMITTED their work on `path`, more recently than the
/// edit record that triggered the notice?
///
/// The victim-side notice fires on EDIT RECORDS, which cannot tell "edited and
/// committed" from "edited and still staged". Measured 2026-08-15: four notices
/// in one day for files whose owner had already committed, against one real
/// absorption. A recipient has to run `git log` every time to find out which.
///
/// This does not SUPPRESS the notice — the asymmetry forbids it. A false alarm
/// costs a `git log`; a missed alarm costs work that the sweep exists to save.
/// So the notice keeps firing and gains the discriminator instead, which is the
/// ethos answer: make the instrument express the difference rather than guess.
///
/// Authorship is by the Amux-Session TRAILER, not `%an` — every lane on this
/// machine commits as the same person, so `%an` cannot discriminate (CLAUDE.md
/// deploy section).
/// Is the NEWEST commit touching `path` the owner's own? (AMUX-3677)
///
/// Answers "is the owner's work in local HEAD", which is the question neither
/// `owner_committed_since` (defeated by a peer refreshing the owner's mtime
/// record) nor `LandedOnOrigin` (unreachable on a lane ahead of origin) can
/// answer on a checkout with unpushed commits.
///
/// Deliberately the NEWEST commit and not merely "any commit of theirs": if a
/// peer has committed this path since, the owner's bytes may have been changed
/// or reverted by that commit, and only the owner can judge it.
/// Has this session EVER written this path, by commit trailer? (AF-420, porting
/// MC-1561 from the local hook.)
///
/// The mirror notice tells a lane their WORK may be lost under someone else's
/// commit. That claim needs the lane to have authored something here, and the
/// only input behind it is an edit record — which on a shared cwd records
/// whoever was ACTIVE, not whoever WROTE. mixpeek-general received the full
/// alarm about a tailspin iconik daily tick they had never opened.
///
/// The exact answer is already on every commit, and the local hook has asked it
/// since MC-1561 (`_never_wrote`). This is the same question, server-side.
///
/// THREE ANSWERS, and the middle one is why this returns Option<bool>.
/// `Some(true)` means the path has trailer-attributed history and none of it is
/// theirs. `Some(false)` means some of it is. `None` means the question could
/// not be asked — no history, or history carrying no trailers at all — and that
/// must NOT read as "they never wrote it", or every repo that does not use
/// trailers would silently suppress every notice.
async fn owner_never_wrote(dir: &str, path: &str, owner: &str) -> Option<bool> {
    if owner.trim().is_empty() {
        return None;
    }
    // HEAD ALONE IS THE WRONG HISTORY, and the existing AMUX-3445 fixture caught
    // this before it shipped. `git log` defaults to HEAD, and on a graft-push
    // checkout a lane's own commits live ONLY on origin/main — local HEAD never
    // advances. Asking HEAD-only therefore reports the lane as a non-writer of a
    // path they landed themselves, which is the same defect AF-421 had one
    // function away: a HEAD-relative question on a checkout whose HEAD is
    // permanently behind.
    //
    // Both refs, falling back to HEAD alone when there is no origin/main (a
    // fresh clone, a test fixture, the cloud image). `git_out` is None on
    // nonzero exit, so the fallback is what runs when the ref is missing.
    let out = match git_out(
        dir,
        &[
            "log",
            "-n",
            "200",
            "--format=%(trailers:key=Amux-Session,valueonly,separator=,)",
            "HEAD",
            "origin/main",
            "--",
            path,
        ],
    )
    .await
    {
        Some(o) => o,
        None => {
            git_out(
                dir,
                &[
                    "log",
                    "-n",
                    "200",
                    "--format=%(trailers:key=Amux-Session,valueonly,separator=,)",
                    "--",
                    path,
                ],
            )
            .await?
        }
    };
    let attributed: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if attributed.is_empty() {
        return None; // no history, or none of it carries a trailer
    }
    let wrote = attributed
        .iter()
        .any(|l| l.split(',').map(str::trim).any(|w| w == owner));
    Some(!wrote)
}

async fn owner_owns_newest_commit(dir: &str, path: &str, owner: &str) -> Option<String> {
    let out = git_out(
        dir,
        &[
            "log",
            "-1",
            "--format=%h%x09%(trailers:key=Amux-Session,valueonly,separator=)",
            "--",
            path,
        ],
    )
    .await?;
    let mut it = out.trim().split('\t');
    let sha = it.next()?.trim();
    let who = it.next().unwrap_or("").trim();
    // An UNTRAILERED commit is not the owner's for this purpose. Reading a
    // missing trailer as a match would hand out receipts on anyone's commit,
    // which is the loud-to-quiet direction this guard must not take.
    (!sha.is_empty() && !owner.is_empty() && who == owner).then(|| sha.to_string())
}

pub(crate) async fn owner_committed_since(
    dir: &str,
    path: &str,
    owner: &str,
    edit_age_secs: i64,
) -> Option<String> {
    // A DIRECTION ASSERTION, not a validation (AF-439).
    //
    // `dir` and `path` are both `&str` and both plausible, so swapping them
    // compiles and runs: `git -C <path> log -- <dir>` fails, this returns None,
    // and the caller reads that as "the owner has not committed" — settled work
    // reported as unsettled, silently, with no error anywhere.
    //
    // Found by `scripts/mutate.sh seams` on its first real run: the swap at
    // commit_nudge.rs:1447 compiled and passed the whole suite. This function
    // HAS a test; the call site's argument ORDER had nothing, which is the
    // seven-instance class this assertion exists to close (mvs-pitr's framing:
    // a missing DIRECTION, invisible from either side alone).
    //
    // At the boundary rather than per call site, so it covers every caller
    // including ones not yet written, and `debug_assert` so it costs nothing in
    // release while failing loudly in every test that gets the order wrong.
    debug_assert!(
        std::path::Path::new(dir).is_dir(),
        "owner_committed_since: `dir` must be a directory, got {dir:?} \
         (arguments swapped with `path`? — AF-439)"
    );
    let out = git_out(
        dir,
        &[
            "log",
            "-8",
            "--format=%h%x09%ct%x09%(trailers:key=Amux-Session,valueonly,separator=)",
            "--",
            path,
        ],
    )
    .await?;
    let now = now_epoch() as i64;
    for line in out.lines() {
        let mut it = line.split('\t');
        let (sha, ts, who) = (it.next()?, it.next()?, it.next().unwrap_or("").trim());
        if who != owner {
            continue;
        }
        let ts: i64 = ts.trim().parse().ok()?;
        // Their commit is STRICTLY NEWER than the edit that triggered this notice,
        // so the work in question is already theirs and in history.
        //
        // Strict, not `<=`: at equal age the two are indistinguishable at
        // one-second resolution, and the tie must fall to "not settled". Getting
        // this backwards tells a victim "nothing at risk" about work that is
        // still only staged — the one direction this function must never get
        // wrong. Caught by the 0-second case in the test below, not by review.
        if (now - ts) < edit_age_secs {
            return Some(sha.to_string());
        }
    }
    None
}

/// What actually happened to a path, for the victim notice. Three states,
/// because two of them need OPPOSITE responses and the first version of this
/// collapsed them (amux, 2026-08-15).
#[derive(Debug, PartialEq)]
pub(crate) enum PathFate {
    /// The owner committed it themselves. Nothing to do.
    SettledByOwner(String),
    /// The BYTES are in HEAD, but under someone else's commit — an absorption
    /// that already happened cleanly. The CODE is safe; only the REASONING is
    /// lost, so the response is "record it on the card", never "check this one".
    /// Keying only on the owner's own trailer reported this as at-risk, which
    /// cries wolf on every absorption that already went fine.
    AbsorbedBy(String, String),
    /// The worktree bytes are byte-identical to origin/main (AMUX-3445): the
    /// work is LANDED, whatever local HEAD thinks. Graft-push lanes ship by
    /// building a dangling commit from origin bytes and pushing it, so the
    /// shared checkout's local HEAD never advances and every grafted edit
    /// permanently reads "differs from HEAD, no commit of yours" — which made
    /// the at-risk warning fire on every peer commit sweeping the file,
    /// forever (two identical warnings in one hour, both resolving to
    /// byte-identical no-ops). Nothing identical to origin can be absorbed or
    /// reverted; carries origin's newest sha on the path for the receipt.
    LandedOnOrigin(String),
    /// AF-420: the path is genuinely dirty, but this lane has NEVER written it —
    /// the path carries trailer-attributed history and none of it is theirs. The
    /// edit record behind the notice is activity in a shared cwd, not authorship,
    /// so there is no work of theirs to lose. Carries the sessions that HAVE
    /// written it, because "not yours" is only actionable beside "theirs".
    ///
    /// DOWNGRADE, NOT SUPPRESSION. The file is still named and the dirt is still
    /// real; what goes is the claim that the reader's reasoning is at stake.
    NotTheirWork(Vec<String>),
    /// The path differs from HEAD and the owner has no commit for it: the work
    /// is genuinely uncommitted and a sweep would take it. This is the state
    /// the AC-355 block exists to prevent.
    AtRisk,
}

/// AF-422: which closing line does this notice deserve?
///
/// "COMMITTED BY YOU" IS A DIFFERENT CLAIM FROM "NOT AT RISK", and the footer
/// conflated them. `all_settled` is `n_at_risk == 0`, which `AbsorbedBy`,
/// `LandedOnOrigin` and `NotTheirWork` all satisfy — and every one of those
/// means committed by SOMEBODY ELSE, or not the reader's at all. So a set of
/// purely-absorbed paths closed with "EVERY path above is already committed by
/// you", asserting the reader's authorship from the same mtime evidence that
/// produced the alarm this sentence was added to soften.
///
/// Reported by mixpeek-general 2026-09-02 on
/// server/infra/gke/chart/templates/_helpers.tpl, whose history holds zero of
/// their commits: "the heuristic added to soften the false alarm asserts
/// authorship on the same mtime evidence that produced the false alarm, and
/// inherits the same defect one level down."
///
/// Pure, because the wording is the product here and the branch it sits in is a
/// 60-line async block nothing could reach — the same reason `victim_path_line`
/// below was pulled out.
/// The notice BODY, which must not prescribe a check the verdict then retracts
/// (AF-505).
///
/// The body was unconditional: "If those are edits you had staged or in flight…",
/// then "Check with: git log -2 --stat -- <path>", then "If your work was
/// absorbed, do not rewrite shared history…", and only THEN the verdict, which
/// for a settled set says "Nothing here needs reconciling."
///
/// Measured across both server logs: 154 victim notices sent, 69 of them (45%)
/// carrying `all paths settled/absorbed/landed`. Every one of those 69 told its
/// reader to run a check and what to do if their work was absorbed, before
/// telling them nothing was at risk. Two lanes paid that check repeatedly in one
/// day — mixpeek-frustrations twice on one file, this lane five times — and every
/// instance came back "nothing to reconcile".
///
/// Same shape as the DIVERGED nudge's generated-file carve-out (AF-428): a caveat
/// placed UNDER a command is read after the command. The fix there was to stop
/// handing the recipe to the class it is wrong for, and it is the fix here.
///
/// The unsettled arm is unchanged. That is the direction that must never get
/// quieter.
pub(crate) fn victim_body(all_settled: bool) -> &'static str {
    if all_settled {
        "This fires on EDIT RECORDS, and an edit record is not authorship on a shared \
         checkout. Nothing below needs action from you; the per-path lines say why."
    } else {
        "This is the mirror of the warning they got. If those are edits you had \
         staged or in flight, they may land under THEIR commit message — the code \
         usually survives, the reasoning does not."
    }
}

/// The remedy block, which only a set with something at risk should receive.
pub(crate) fn victim_remedy(all_settled: bool, first_path: &str) -> String {
    if all_settled {
        String::new()
    } else {
        format!(
            "\n\nCheck with:  git log -2 --stat -- {first_path}\n\
             If your work was absorbed, do not rewrite shared history — record the \
             reasoning where it belongs (a follow-up commit, or the card) and say so."
        )
    }
}

pub(crate) fn victim_verdict(all_settled: bool, all_mine: bool) -> &'static str {
    if all_settled && all_mine {
        "\n\nEVERY path above is already committed by you, so this is almost certainly \
         noise — the notice fires on EDIT RECORDS and cannot tell \"edited and committed\" \
         from \"edited and staged\" on its own. Kept rather than suppressed because a \
         false alarm costs you a glance and a missed one costs work."
    } else if all_settled {
        "\n\nNothing above is at risk, but they are NOT all yours — some were committed by \
         another session, landed on origin, or carry no commit of yours at all, and each \
         line above says which. The notice fires on EDIT RECORDS, and an edit record is not \
         authorship on a shared checkout. Nothing here needs reconciling."
    } else {
        "\n\nAt least one path has no commit of yours since the edit — that is the one to \
         reconcile."
    }
}

/// The victim notice's per-path line, pure so the wording is testable
/// (MG-1484). Returns (line, counts_as_at_risk). The distinction the incident
/// demanded: an AtRisk path whose owner's record is a RESTORE carries no
/// authored content — "your WORK is at risk" plus "record your reasoning"
/// operated on an empty set, and the reader had to disprove the warning by
/// hand. Say what the record actually was.
/// The two flags the mirror notice's footer rests on, derived from the fates
/// and nothing else.
///
/// EXTRACTED SO THEY CAN BE PINNED (AF-422). Both lived inline at the emitter,
/// and `scripts/mutate.sh survey` found both SURVIVING the whole `git_guard`
/// suite: `n_at_risk == 0` flipped to `>= 0` (so every notice claims everything
/// is settled, deleting the loud arm entirely) and `all_mine`'s `.all()` flipped
/// to `.any()` (so one settled path among ten absorbed ones restores the exact
/// possessive this card was filed to remove). The card's own acceptance
/// criterion asked for both arms, and only the quiet one was held.
///
/// `all_settled` and `all_mine` are DIFFERENT CLAIMS and the footer conflated
/// them once already: AbsorbedBy, LandedOnOrigin and NotTheirWork all satisfy
/// "nothing at risk" and every one of them means committed by somebody else, or
/// not yours at all. Only SettledByOwner supports the possessive.
///
/// Takes the per-path `at_risk` flags the emitter already computed rather than
/// re-deriving them: `victim_path_line` decides at-risk from the fate AND the
/// provenance (a `restore` touch is downgraded), so recomputing it here from
/// the fate alone would be a second, quietly different implementation of the
/// question — which is the drift this card is about, one layer down.
/// The clause after "includes N file(s)" in the victim notice's HEADLINE.
///
/// AF-539. The headline used to be the fixed string "whose edit records are
/// YOURS", printed above per-path lines that could each retract it — including
/// `AbsorbedBy`, which says "committed by `X` ... not by you", and
/// `NotTheirWork`, which exists to say exactly that. mixpeek-cicd received two
/// notices with opposite per-path verdicts under an identical headline and
/// reported the guard as unable to tell them apart; the per-path lines had told
/// them apart correctly both times. What they actually read was the envelope,
/// because the demotion lives one line BELOW the claim it demotes and the
/// capitalised assertion is what makes you look.
///
/// The fleet CLAUDE.md already names this shape: a summary line must be
/// COMPUTED, never written, because the eye reads a summary as the RESULT of the
/// lines under it rather than as an independent claim sitting beside them. The
/// test for it is what input would change this output — for a constant, none.
///
/// So it is derived from the same `fates` the per-path lines are. A path is
/// DISOWNED when the notice is about to attribute it to someone else; when every
/// path is disowned the headline may not say YOURS.
pub(crate) fn victim_headline(fates: &[PathFate], owner: &str) -> String {
    let disowned = fates
        .iter()
        .filter(|f| match f {
            PathFate::NotTheirWork(_) => true,
            PathFate::AbsorbedBy(_, who) => who != owner,
            _ => false,
        })
        .count();
    if fates.is_empty() || disowned == 0 {
        "whose edit records are YOURS".to_string()
    } else if disowned == fates.len() {
        "that carry an edit record of yours — but NONE of them look like your work, \
         per the lines below"
            .to_string()
    } else {
        format!(
            "that carry an edit record of yours — {disowned} of {} attributed to another \
             session, per the lines below",
            fates.len()
        )
    }
}

pub(crate) fn victim_flags(fates: &[PathFate], at_risk: &[bool]) -> (bool, bool) {
    let all_settled = !at_risk.iter().any(|r| *r);
    let all_mine = !fates.is_empty()
        && fates
            .iter()
            .all(|f| matches!(f, PathFate::SettledByOwner(_)));
    (all_settled, all_mine)
}

pub(crate) fn victim_path_line(
    pth: &str,
    fate: &PathFate,
    provenance: &str,
    owner: &str,
) -> (String, bool) {
    match fate {
        PathFate::SettledByOwner(sha) => (
            format!("  {pth}  — already committed by you in {sha}; nothing at risk"),
            false,
        ),
        // Absorbed but SAFE. The bytes are in HEAD under someone else's
        // commit, so the code is fine and only the reasoning is stranded —
        // point at the card, do not send anyone hunting for lost work.
        // Reporting this as at-risk is what cries wolf on every absorption
        // that went fine.
        // AF-422: THE ABSORPTION ARM NEVER INHERITED THE PROVENANCE BRANCH the
        // at-risk arms below have had since AMUX-3778 and MG-1484.
        //
        // "your CODE is safe, record the REASONING on the card" presumes the
        // reader HAD reasoning here. That holds when their claim is a recorded
        // write; it does not when the claim is a cwd mtime or a restore, and
        // then the sentence sends them to document work that never existed.
        //
        // Reported by mixpeek-general 2026-09-02, who received BOTH forms from
        // this emitter within an hour: the at-risk arm on one file correctly
        // said "your claim here is OBSERVED (a file mtime moved during one of
        // your Bash commands), not a recorded edit", and the absorption arm on
        // server/infra/gke/chart/templates/_helpers.tpl said "absorbed into
        // 3cb19fde1b under byo-ray" and nothing else. Their case was
        // `mine_provenance == "observed"`. The value was reaching the mirror;
        // this arm was not reading it.
        //
        // WHY THE OBVIOUS FIX IS WRONG, recorded so nobody re-derives it:
        // gating this on `owner_never_wrote` (AF-420's check, which the report
        // originally asked for) deletes the signal. Real absorption means the
        // victim's UNCOMMITTED work was swept into someone else's commit, so
        // they legitimately have no commit on the path — the check returns true
        // for exactly the case this arm exists to report. Commit history cannot
        // separate the two; provenance can, because a real absorption is
        // transcript-backed and an mtime echo is not.
        //
        // Still not at-risk (`false`) in every arm: absorption is not lost work,
        // and that was never the defect. Only the claim about whose reasoning is
        // stranded changes.
        PathFate::AbsorbedBy(sha, who) if provenance == "restore" => (
            format!(
                "  {pth}  — absorbed into {sha} under `{who}`. Your only recorded touch here \
                 is a RESTORE from a committed ref (no authored content of yours; MG-1484), \
                 so there is no reasoning of yours to record"
            ),
            false,
        ),
        // ANSWER THE QUESTION INSTEAD OF ASSIGNING IT (mixpeek-cicd, 2026-09-03).
        //
        // They received this three times in one day, on three different shas,
        // all peers' one-line appends to FRUSTRATIONS.md, and resolved every
        // one the same way: run `git log`, read the Amux-Session trailer, see a
        // peer's name, conclude not mine. Zero reconciled. Their point is that
        // the notice ALREADY HAS that answer — `who` is read from the commit's
        // Amux-Session trailer in `path_fate` (:793), not from the mtime that
        // produced the claim — so it was asking the reader to re-derive
        // something it had already computed. A true-negative that still costs a
        // command is one people learn to skim, and skimming is what breaks it on
        // the day the answer is different.
        //
        // I DID NOT TAKE THEIR PROPOSED WORDING. They suggested "almost
        // certainly not yours; nothing to do", and flagged the case it must not
        // swallow: a genuine absorption where a peer's `git add` sweeps in a
        // file the recipient actually wrote. They reasoned that `observed`
        // provenance excludes it, because observed means no recorded edit.
        //
        // It does not exclude it. `observed` is exactly what a Bash-authored
        // edit produces — the AF-123 hook pair exists to catch writes that never
        // go through the Edit tool — and `cat >> FRUSTRATIONS.md <<EOF` is the
        // NORMAL way that particular file gets written on this fleet. So for the
        // very file that prompted the report, "observed" is as consistent with
        // "you wrote it in a shell" as with "a peer wrote it under your cwd".
        //
        // So: state both facts and name the ONE condition that separates them,
        // which the reader can answer from memory in a beat rather than from
        // `git log`. That keeps the cost at zero in the common case without
        // asserting a conclusion the evidence does not carry.
        PathFate::AbsorbedBy(sha, who)
            if provenance == "observed" && who != owner && who != "(untrailered)" =>
        {
            (
                format!(
                    "  {pth}  — committed by `{who}`, per the Amux-Session trailer on {sha}, not \
                     by you. Your only claim on this path is an OBSERVED mtime, which a peer \
                     writing under your cwd produces identically. NOT YOURS unless you wrote it \
                     through a shell command (a heredoc append leaves exactly this record) — if \
                     you did, your content is in {sha} under their name and the reasoning is \
                     worth putting on the card. If you did not, there is nothing to do here."
                ),
                false,
            )
        }
        PathFate::AbsorbedBy(sha, who) if provenance == "observed" => (
            format!(
                "  {pth}  — absorbed into {sha} under `{who}`; your CODE is safe. NOTE: your \
                 claim here is OBSERVED (a file mtime moved during one of your Bash commands), \
                 not a recorded edit — on a shared checkout a peer writing under your cwd looks \
                 identical from here. Check whether you actually wrote this before recording \
                 reasoning for it"
            ),
            false,
        ),
        PathFate::AbsorbedBy(sha, who) => (
            format!(
                "  {pth}  — absorbed into {sha} under `{who}`; your CODE is safe, \
                 record the REASONING on the card"
            ),
            false,
        ),
        // AMUX-3445: landed on origin = a receipt, never a warning. The old
        // at-risk line here cost both sides a reconciliation cycle per peer
        // commit, forever, on graft-push lanes whose local HEAD never moves.
        PathFate::LandedOnOrigin(sha) => (
            format!(
                "  {pth}  — byte-identical to origin/main{}; nothing can be absorbed or \
                 reverted (local HEAD is just behind — graft-push lane)",
                if sha.is_empty() {
                    String::new()
                } else {
                    format!(" (as of {sha})")
                }
            ),
            false,
        ),
        // AF-420: named, not accused. The dirt is real and the file is still
        // printed; what is dropped is the claim that THEIR reasoning is at
        // stake, which is the sentence that makes a careful lane stop and
        // verify. `counts_as_at_risk` is false — this must not inflate the
        // count the notice leads with.
        PathFate::NotTheirWork(writers) => {
            let who = if writers.is_empty() {
                String::new()
            } else {
                format!(" (written here by {})", writers.join(", "))
            };
            (
                format!(
                    "  {pth}  — dirty, but you have no commit to this path{who}; the record \
                     behind this notice is activity in a shared checkout, not authorship, so \
                     none of your work is in it (MC-1561)"
                ),
                false,
            )
        }
        PathFate::AtRisk if provenance == "restore" => (
            format!(
                "  {pth}  — your only recorded touch here is a RESTORE from a committed ref \
                 (no authored content of yours; MG-1484). Nothing of your work can be lost; \
                 if the restore mattered, re-check the path after their commit lands"
            ),
            false,
        ),
        // AN OBSERVED CLAIM IS CIRCUMSTANTIAL, and says so (AMUX-3778).
        //
        // The record is a cwd mtime the Bash hook pair caught, not a recorded
        // write. On a shared checkout that CANNOT distinguish your write from a
        // peer's write in the same window: the hook walks the command's cwd and
        // claims every file whose mtime moved, with no check that the command
        // touched it. Live specimen (AMUX-3763): mixpeek-general was warned
        // about humongous's brand-new file and both lanes lost a turn.
        //
        // Still flagged, still `true` for the at-risk count — the guard exists
        // because absorption is real and under-warning is the expensive
        // direction. What changes is that the sentence stops asserting a
        // recorded write it does not have.
        PathFate::AtRisk if provenance == "observed" => (
            format!(
                "  {pth}  — differs from HEAD and you have no commit for it. NOTE: your claim \
                 here is OBSERVED (a file mtime moved during one of your Bash commands), not a \
                 recorded edit. On a shared checkout a peer writing under your cwd looks \
                 identical from here, so check whether this is actually yours before acting"
            ),
            true,
        ),
        PathFate::AtRisk => (
            format!(
                "  {pth}  — differs from HEAD and you have no commit for it; \
                 the WORK ITSELF is at risk — CHECK THIS ONE"
            ),
            true,
        ),
    }
}

/// Decide between the three. Content-in-HEAD is checked with `git diff HEAD`,
/// which answers "are these bytes committed by ANYONE" — the question the
/// trailer-only check could not ask.
pub(crate) async fn path_fate(
    dir: &str,
    path: &str,
    owner: &str,
    edit_age_secs: i64,
    provenance: &str,
) -> PathFate {
    if let Some(sha) = owner_committed_since(dir, path, owner, edit_age_secs).await {
        return PathFate::SettledByOwner(sha);
    }
    // AN INFERRED RECORD IS NOT EVIDENCE THE OWNER WROTE ANYTHING (AMUX-3677).
    //
    // `owner_committed_since` asks whether the owner's commit is newer than the
    // EDIT that triggered this notice. For an `inferred` record that operand is
    // an mtime which moved during one of the owner's Bash commands — and a
    // PEER'S WRITE PRODUCES EXACTLY THAT. So the committing peer refreshes the
    // victim's record past the victim's own commit, and the check that should
    // have said "settled" misses.
    //
    // The rescue below cannot fire either: `LandedOnOrigin` needs the bytes to
    // match origin/main, and on a lane with unpushed commits — this repo, most
    // of the time, 44 commits deep while the push was blocked — that arm is
    // unreachable by construction. AMUX-3445 added it for the MIRROR lane, a
    // graft-push checkout whose local HEAD never advances; the lane whose HEAD
    // is AHEAD had no equivalent.
    //
    // Specimen, 2026-08-24 16:00: `browser.rs` reported "differs from HEAD and
    // you have no commit for it; the WORK ITSELF is at risk" to amux, whose
    // 02197674 was the newest commit on that path, twenty minutes old, with a
    // clean worktree.
    //
    // So: if the owner's record is INFERRED and the newest commit touching the
    // path is the OWNER'S OWN, their work is in HEAD and the current dirt
    // belongs to the committer. `firsthand` is deliberately excluded — a real
    // recorded edit newer than the owner's commit IS at risk, and that is the
    // direction this must never get wrong.
    if provenance == "inferred" {
        if let Some(sha) = owner_owns_newest_commit(dir, path, owner).await {
            return PathFate::SettledByOwner(sha);
        }
    }
    // Empty `git diff HEAD -- path` means the working tree matches HEAD, i.e.
    // whatever was written is committed — by someone.
    let dirty = git_out(dir, &["diff", "HEAD", "--name-only", "--", path])
        .await
        .map(|o| !o.trim().is_empty())
        .unwrap_or(true); // unreadable -> assume at risk, never reassure
    if dirty {
        // AMUX-3445: worktree-vs-HEAD is the wrong risk discriminator on a
        // graft-push checkout — local HEAD never advances there, so a landed
        // graft reads dirty forever. The discriminator that matters is
        // worktree-vs-ORIGIN: bytes identical to origin/main cannot be
        // absorbed or reverted. `git_out` is None on nonzero exit, so a real
        // difference, a missing origin ref, or any git failure all fall
        // through to AtRisk — the loud direction stays the default.
        //
        // BOTH trees, because the commit takes the STAGED blob (backend's
        // amendment, measured same-day: worktree == origin while the INDEX
        // held a pre-graft copy 44 lines behind — a receipt on that state
        // talks the victim out of checking while the pending commit would
        // revert their landed lines). Worktree-clean AND index-clean against
        // origin, or it stays AtRisk.
        // AF-421: THE INDEX CONDITION ONLY BITES WHEN THE PATH IS STAGED.
        //
        // The index guard above is right about its hazard and wrong about its
        // scope. It exists because the commit takes the STAGED blob, so an index
        // holding a pre-graft copy would revert landed lines while the receipt
        // talked the victim out of checking. That hazard needs the path to be IN
        // the pending commit. For an UNSTAGED path the index simply mirrors
        // local HEAD — nothing will be committed for it, and there is nothing to
        // revert.
        //
        // And local HEAD is exactly what never advances on a graft-push
        // checkout, which is the checkout class AMUX-3445 added this rescue FOR.
        // So `index == origin/main` is structurally unsatisfiable there for
        // every path the lane has not staged, and the rescue could not fire on
        // the lanes it was written for.
        //
        // MEASURED on the mirror checkout, 2026-09-02, reported by
        // mixpeek-general:
        //     276  paths dirty vs local HEAD
        //     181  worktree byte-identical to origin/main (landed)
        //       5  reached LandedOnOrigin
        //     176  landed, NOT STAGED AT ALL, reported "your WORK is at risk"
        // Their specimen, customers/tailspin/archived/2026-07-07-iconik-sync-
        // evidence.md: worktree and origin/main both bdf5759be7, index and local
        // HEAD both d3c6f395b0. Cond1 passes, cond2 fails, and the file is one
        // they had never opened.
        //
        // THE LOUD DIRECTION IS STILL THE DEFAULT. A staged path must still
        // match origin on BOTH trees, so backend's amendment specimen — worktree
        // == origin while the index held a pre-graft copy 44 lines behind —
        // stays AtRisk exactly as before.
        //
        // `git diff --cached --quiet HEAD` exits nonzero when there IS a staged
        // change, and `git_out` is None on nonzero exit, so `is_none()` reads as
        // "this path is staged".
        let path_is_staged = git_out(dir, &["diff", "--cached", "--quiet", "HEAD", "--", path])
            .await
            .is_none();
        let index_ok = !path_is_staged
            || git_out(
                dir,
                &["diff", "--quiet", "--cached", "origin/main", "--", path],
            )
            .await
            .is_some();
        if git_out(dir, &["diff", "--quiet", "origin/main", "--", path])
            .await
            .is_some()
            && index_ok
        {
            let sha = git_out(
                dir,
                &["log", "origin/main", "-1", "--format=%h", "--", path],
            )
            .await
            .unwrap_or_default()
            .trim()
            .to_string();
            return PathFate::LandedOnOrigin(sha);
        }
        // AF-420: before claiming their WORK is at risk, ask whether they have
        // ever written this path. `Some(true)` means the path HAS
        // trailer-attributed history and none of it is theirs — a reader, not an
        // author. `None` (no history, or none carrying trailers) falls through
        // to AtRisk, because "could not ask" must never read as "never wrote".
        if let Some(true) = owner_never_wrote(dir, path, owner).await {
            let writers = git_out(
                dir,
                &[
                    "log",
                    "-n",
                    "50",
                    "--format=%(trailers:key=Amux-Session,valueonly,separator=,)",
                    "--",
                    path,
                ],
            )
            .await
            .map(|o| {
                let mut v: Vec<String> = o
                    .lines()
                    .flat_map(|l| l.split(','))
                    .map(|w| w.trim().to_string())
                    .filter(|w| !w.is_empty())
                    .collect();
                v.sort();
                v.dedup();
                v.truncate(3);
                v
            })
            .unwrap_or_default();
            return PathFate::NotTheirWork(writers);
        }
        return PathFate::AtRisk;
    }
    let last = git_out(
        dir,
        &[
            "log",
            "-1",
            "--format=%h%x09%(trailers:key=Amux-Session,valueonly,separator=)",
            "--",
            path,
        ],
    )
    .await
    .unwrap_or_default();
    let mut it = last.trim().split('\t');
    let sha = it.next().unwrap_or("").trim().to_string();
    let who = it.next().unwrap_or("").trim().to_string();
    if sha.is_empty() {
        return PathFate::AtRisk;
    }
    // Self-absorption is SETTLED, not absorption. This arm is reachable with
    // who == owner when the owner's newest EDIT RECORD postdates their own
    // last commit (a peer's write moved the file's mtime under one of the
    // owner's commands, refreshing the record), so owner_committed_since
    // correctly misses — and the notice then read "absorbed into a08d120
    // under `amux`", ADDRESSED TO amux, about amux's own commit. Your own
    // commit carrying your bytes is nothing to reconcile.
    if who == owner {
        return PathFate::SettledByOwner(sha);
    }
    PathFate::AbsorbedBy(
        sha,
        if who.is_empty() {
            "(untrailered)".into()
        } else {
            who
        },
    )
}

/// py:19380 `_repo_root`, memoized — a commit is latency-sensitive and this is
/// called once per session per check.
///
/// Deliberately diverges on ONE point: python memoized the empty string too,
/// so a directory probed before its repo existed stayed permanently
/// unresolvable, and unresolvable means the cotenant pairing silently falls
/// back to string equality (the AMUX-2337 blindness). Failures are not cached.
static REPO_ROOT_MEMO: Mutex<Option<BTreeMap<String, String>>> = Mutex::new(None);

async fn repo_root(dir: &str) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    if let Ok(g) = REPO_ROOT_MEMO.lock() {
        if let Some(hit) = g.as_ref().and_then(|m| m.get(dir)).cloned() {
            return Some(hit);
        }
    }
    let root = git_out(dir, &["rev-parse", "--show-toplevel"])
        .await
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    if let Ok(mut g) = REPO_ROOT_MEMO.lock() {
        g.get_or_insert_with(BTreeMap::new)
            .insert(dir.to_string(), root.clone());
    }
    Some(root)
}

// ---------------------------------------------------------------------------
// Transcript-derived edit records (py:19207 `_session_recent_edit_paths`)
// ---------------------------------------------------------------------------

const EDIT_TOOL_NAMES: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// py `_PATHLIKE_RE`. Deliberately loose — the mtime check is what decides
/// ownership, not this regex.
fn pathlike_re() -> &'static regex::Regex {
    static RE: Mutex<Option<&'static regex::Regex>> = Mutex::new(None);
    let mut g = RE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = *g {
        return r;
    }
    // The pattern is a compile-time constant and known good; the leak is a
    // one-time 'static promotion, not per-call.
    let r: &'static regex::Regex = Box::leak(Box::new(
        regex::Regex::new(r"[\w./~-]*[\w-]+\.[A-Za-z0-9]{1,8}").expect("static regex"),
    ));
    *g = Some(r);
    r
}

/// One session's edit records plus whether we could actually SEE its
/// transcript. `transcript_found=false` is the difference between "this
/// session edited nothing" and "this session is invisible to the guard" —
/// identical `paths` maps, opposite meanings, and only the second one can let
/// a sweep through.
#[derive(Clone, Default)]
struct EditScan {
    paths: HashMap<String, f64>,
    /// Paths whose LATEST record came from a restore-shaped command
    /// (`git checkout <ref> -- p`, `git restore`). An edit record is not
    /// authored content (MG-1484): a restore writes bytes that equal a
    /// committed ref, so telling its author "your WORK is at risk" hands them
    /// a remedy that operates on an empty set. A later Edit/Write or mutating
    /// Bash on the same path clears the mark — kind follows the latest record.
    restores: HashMap<String, f64>,
    transcript_found: bool,
}

type EditCacheKey = (String, u64, bool);
static EDIT_CACHE: Mutex<Option<HashMap<EditCacheKey, (f64, EditScan)>>> = Mutex::new(None);

fn parse_ts(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_millis()) / 1000.0);
    }
    // `datetime.fromisoformat` also accepts a naive stamp; python then read it
    // as local time. Claude's transcripts are always Z-suffixed, so this is a
    // fallback, and UTC is the safe reading: guessing local could shift a
    // record by hours and silently drop it out of the window.
    chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|n| n.and_utc().timestamp() as f64)
}

/// AMUX-3128: does a shell command write a file via an output redirection?
/// `> f`, `>> f`, `&> f` write a file; fd dups (`2>&1`, `>&2`) do not. Used to
/// keep `is_pure_read_command` from treating `echo x > f` as a read.
fn has_output_redirection(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'>' {
            let mut j = i + 1;
            if j < b.len() && b[j] == b'>' {
                j += 1;
            }
            while j < b.len() && matches!(b[j], b' ' | b'\t') {
                j += 1;
            }
            // `>&...` is a file-descriptor dup/merge, not a write to a file.
            if j < b.len() && b[j] != b'&' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// AMUX-3128: a purely read-only shell command must not mint an INFERRED edit
/// record. `recent_edit_paths` claims a Bash-named path when the file's mtime
/// moved within the slack window, but that cannot tell "I wrote foo.md" from "I
/// READ foo.md while a peer wrote it": a lane that ran `head -40 digests/x.md`
/// (a read) was flagged as a co-author of the digest because its mtime happened
/// to move under the digest producer's write. So if EVERY segment of the command
/// leads with a known read-only tool AND there is no output redirection, claim
/// nothing. Conservative on purpose: anything unrecognized (`sed -i`, `cp`, `mv`,
/// python heredocs, a prefixed `sudo head`) falls through to the mtime gate
/// exactly as before, so no real inferred WRITE loses its attribution — only the
/// unambiguous readers are excluded.
const READ_ONLY_VERBS: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "wc",
    "stat",
    "file",
    "find",
    "cmp",
    "diff",
    "sort",
    "uniq",
    "cut",
    "column",
    "od",
    "xxd",
    "hexdump",
    "tree",
    "du",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "sha256sum",
    "md5sum",
    "nl",
    "tac",
    "pwd",
    "echo",
    "printf",
    // `read` consumes stdin into a shell variable and cannot touch a file.
    // Reached via `while read -r l; do ...; done`, where stripping `while` leaves
    // it as the segment's verb (AMUX-2841 fix, 2026-09-04).
    "read",
    // `cd` cannot modify anything, and its ABSENCE silently undid the
    // git-read exemption directly below: `git show f` was correctly a read,
    // while `cd /repo && git show f` was not, because the FIRST segment's
    // verb decided the whole command. `cd` is the most common prefix in this
    // repo's own workflow, so the exemption was defeated in the majority of
    // real invocations — 117 of 191 inferred-edit records in 24h had
    // verb=cd (AEAB-24). Safe because a real mutation still trips either the
    // output-redirection check above or its own non-read verb in a later
    // segment; `cd x && rm f`, `cd x && sed -i`, `cd x && git commit` and
    // `cd x && cat > f <<EOF` all remain non-read, and the test below pins
    // exactly that.
    "cd",
];
const GIT_READ_SUBCMDS: &[&str] = &[
    "show",
    "log",
    "diff",
    "status",
    "blame",
    "grep",
    "cat-file",
    "shortlog",
    "describe",
    "rev-parse",
    "rev-list",
    "ls-files",
    "ls-tree",
    "reflog",
    "whatchanged",
    "annotate",
    "name-rev",
    "show-ref",
    "for-each-ref",
];
/// Paths a command names only as SOURCE operands, which it therefore READS and
/// never writes.
///
/// AF-550. `is_pure_read_command` already spares a command that writes nothing
/// (AMUX-3128), but `cp SRC DST` writes, so it falls through to the mtime gate
/// with BOTH paths claimable — and in POSIX `cp` every operand but the last is
/// a source that is opened read-only. When a peer is editing SRC, their write
/// moves its mtime while the copy runs and the gate mints an edit record for
/// the reader on a file the command provably did not touch.
///
/// Measured 2026-09-07: amux-testing-e2e held the fix to a test this lane had
/// broken on origin/main. To verify their fix before asking them to land it,
/// this lane copied the file OUT to a detached worktree — shared to scratch,
/// never the reverse. The guard then told them "the WORK ITSELF is at risk"
/// from the lane that had only checked their work. That warning is the one
/// sentence meant to stop a commit, and it fired on careful verification. Same
/// direction as the `git show`/`sed` carve-outs above: the harder a peer checks
/// your output, the more the guard blocks you.
///
/// A path that is a DESTINATION anywhere in the command stays claimable, so
/// `cp a.rs b.rs; cp b.rs c.rs` still attributes `b.rs`. Only paths that are
/// exclusively sources are spared.
/// The paths a command could CLAIM as an edit, before the mtime gate.
///
/// Extracted from `recent_edit_paths` so the carve-outs are testable at the
/// layer that decides (AF-550). The function-level test for `source_only_paths`
/// pinned the helper and NOT the wiring: mutating the call site
/// (`if source_only.contains(cand)` -> `if false`) left all 73 git_guard tests
/// green, so unwiring the carve-out entirely changed no test. That is ethos
/// rule 7's case exactly, a check pinning the wrong layer being as green as one
/// pinning the right layer.
///
/// Returns candidates only. Whether a candidate is really an edit is still the
/// mtime gate's call, which is what keeps "naming a path" from meaning "writing
/// it".
fn claimable_path_candidates(cmd: &str) -> Vec<String> {
    if cmd.is_empty() || is_pure_read_command(cmd) {
        return Vec::new();
    }
    let source_only = source_only_paths(cmd);
    pathlike_re()
        .find_iter(cmd)
        .filter_map(|m| {
            let cand = m.as_str().trim_matches(|c| "'\"),;:".contains(c));
            if cand.len() < 4 || source_only.contains(cand) {
                return None;
            }
            Some(cand.to_string())
        })
        .collect()
}

fn source_only_paths(cmd: &str) -> std::collections::HashSet<String> {
    const COPY_VERBS: &[&str] = &["cp", "install"];
    let mut sources: std::collections::HashSet<String> = Default::default();
    let mut dests: std::collections::HashSet<String> = Default::default();
    for seg in cmd.split(['|', ';', '&', '\n', '(', ')', '`']) {
        let seg = seg.trim();
        let Some(tok) = seg.split_whitespace().next() else {
            continue;
        };
        let verb = Path::new(tok)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tok);
        if !COPY_VERBS.contains(&verb) {
            continue;
        }
        // Operands only: a flag is not a path, and `cp` takes no flag arguments
        // that could be mistaken for one.
        let operands: Vec<&str> = seg
            .split_whitespace()
            .skip(1)
            .filter(|t| !t.starts_with('-'))
            .map(|t| t.trim_matches(|c| "'\"),;:".contains(c)))
            .filter(|t| !t.is_empty())
            .collect();
        // With fewer than two operands there is no identifiable destination, so
        // claim nothing either way rather than guess.
        if operands.len() < 2 {
            continue;
        }
        let (last, rest) = operands.split_last().expect("len >= 2");
        dests.insert((*last).to_string());
        for src in rest {
            sources.insert((*src).to_string());
        }
    }
    sources.retain(|p| !dests.contains(p));
    sources
}

fn is_pure_read_command(cmd: &str) -> bool {
    if has_output_redirection(cmd) {
        return false;
    }
    // `git <read-subcommand>` is how a careful VERIFIER reads a file — `git show`,
    // `git log --stat`, `git diff`, `git grep`, `git blame` to chase a specific
    // row (AMUX-3128 follow-up, gtm-ticker). The verb is `git`, which is NOT in
    // READ_ONLY_VERBS, so these minted an inferred edit record and flagged the
    // reader as co-author of the file they were only inspecting — blocking the
    // real committer, and worse, punishing careful verification: the harder a peer
    // checks your output, the more it blocks you, which trains toward GN=1 where
    // the guard stops protecting anything. WRITE subcommands (add/commit/checkout/
    // reset/restore/rm/mv/apply/stash/merge/rebase/pull/am/…) are ABSENT on
    // purpose, so a real working-tree mutation still falls through to the mtime
    // gate and keeps its attribution.
    let mut saw = false;
    for seg in cmd.split(['|', ';', '&', '\n', '(', ')', '`']) {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        // AF-126: a comment segment writes nothing. `set -x; # note; cat f`
        // used to force the whole command non-read because verb `#` is not a
        // read verb — and with the mtime gate, that minted records off a
        // PEER's concurrent write (measured live: a lane's union-merge READS
        // of frustrations.md claimed the file while its author was writing
        // it, costing them a full-diff reconcile of their own commit).
        if seg.starts_with('#') {
            continue;
        }
        saw = true;
        let Some(tok) = seg.split_whitespace().next() else {
            return false;
        };
        let verb = Path::new(tok)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tok);
        if verb == "git" {
            // Find the subcommand, skipping global flags and the argument of the
            // arg-taking ones (`-C <dir>`, `-c <cfg>`), then require it be read-only.
            // A bare `git` or a write/unknown subcommand falls through (return
            // false) exactly as before — conservative by design.
            let mut rest = seg.split_whitespace().skip(1);
            let mut sub = None;
            while let Some(t) = rest.next() {
                if t == "-C" || t == "-c" {
                    rest.next(); // consume its argument
                    continue;
                }
                if t.starts_with('-') {
                    continue; // other global flag, e.g. --no-pager
                }
                sub = Some(t);
                break;
            }
            match sub {
                Some(s) if GIT_READ_SUBCMDS.contains(&s) => continue,
                _ => return false,
            }
        }
        if verb == "sed" {
            if sed_is_pure_read(seg) {
                continue;
            }
            return false;
        }
        // SHELL STRUCTURE IS NOT A COMMAND (AMUX-2841's first observed specimen,
        // 2026-09-04). `for c in A B; do git show HEAD:f | grep -c x; done` splits
        // into verbs [for, do, git, grep, done], and `for`/`do`/`done` are not read
        // verbs, so a loop wrapping nothing but reads was classified as a potential
        // write. Its paths then went to the mtime gate, and while a PEER was
        // committing frustrations.md the gate minted a self-claim on a file this
        // lane had only read. That is the exact trigger AMUX-2841 was filed on and
        // waited for a specimen since 2026-08-11; it produced two in one session.
        //
        // IDENTICAL TO THE `cd` CASE directly above, which cost 117 of 191
        // inferred-edit records in 24h (AEAB-24): one non-command token at the
        // front of a segment decided the whole command.
        //
        // SAFE FOR THE SAME REASON. The check is conjunctive: EVERY segment must
        // read, so `for f in *; do rm $f; done` still fails on the `rm` segment.
        // Adding structure words cannot make a mutation look like a read; it only
        // stops structure from making a read look like a mutation.
        // STRIP leading structure and check what FOLLOWS it. Skipping the whole
        // segment was the first version of this fix and the negative cell caught
        // it in one run: `for f in *.rs; do rm $f; done` splits to
        // ["for f in *.rs", "do rm $f", "done"], and skipping on `do` never
        // examined the `rm`. Structure must not be able to hide a command behind
        // it, which is the entire safety property here.
        let mut toks = seg.split_whitespace().skip_while(|t| {
            let v = Path::new(t)
                .file_name()
                .and_then(|x| x.to_str())
                .unwrap_or(t);
            SHELL_STRUCTURE.contains(&v)
        });
        let verb = match toks.next() {
            // Nothing but structure (`done`, `fi`, `esac`). Reads nothing, writes
            // nothing, decides nothing.
            None => continue,
            Some(t) => Path::new(t)
                .file_name()
                .and_then(|x| x.to_str())
                .unwrap_or(t),
        };
        // Inside a test expression. `if [ -f a.md ]; then cat a.md; fi` leaves
        // `-f a.md ]` once `if` and `[` are stripped, and a command never begins
        // with a dash. `[ ... ]` evaluates a condition and runs nothing.
        if verb.starts_with('-') || verb == "]" || verb == "]]" {
            continue;
        }
        // `for c in AF-1 AF-2` leaves `c in AF-1 AF-2` once `for` is stripped, and
        // the loop VARIABLE is not a command. A segment whose head is a bare word
        // followed by the `in` keyword is a for/case header and runs nothing.
        if seg.split_whitespace().any(|t| t == "in")
            && SHELL_STRUCTURE.contains(
                &Path::new(seg.split_whitespace().next().unwrap_or(""))
                    .file_name()
                    .and_then(|x| x.to_str())
                    .unwrap_or(""),
            )
        {
            continue;
        }
        // Re-run the git and sed arms against the STRIPPED verb, so `do git show f`
        // gets the same treatment as `git show f`.
        if verb == "git" {
            let after: Vec<&str> = seg
                .split_whitespace()
                .skip_while(|t| SHELL_STRUCTURE.contains(t))
                .collect();
            let mut rest = after.into_iter().skip(1);
            let mut sub = None;
            while let Some(t) = rest.next() {
                if t == "-C" || t == "-c" {
                    rest.next();
                    continue;
                }
                if t.starts_with('-') {
                    continue;
                }
                sub = Some(t);
                break;
            }
            match sub {
                Some(x) if GIT_READ_SUBCMDS.contains(&x) => continue,
                _ => return false,
            }
        }
        // A stray delimiter left by splitting on `(` and `)`. `echo "x $(git show
        // f | grep y)"` yields a final segment of `"`, whose "verb" is `"` — not a
        // read verb, so the same false claim followed. A token with no alphanumeric
        // character is punctuation the split produced, never a command.
        if !verb.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        if !READ_ONLY_VERBS.contains(&verb) {
            return false;
        }
    }
    saw
}

/// Shell keywords and builtins that STRUCTURE a command without running one.
///
/// Deliberately not merged into `READ_ONLY_VERBS`: that list means "a command
/// that reads", and `done` reads nothing. Keeping them apart is what makes the
/// safety argument legible — structure is skipped, commands are checked.
const SHELL_STRUCTURE: &[&str] = &[
    "for", "do", "done", "while", "until", "if", "then", "elif", "else", "fi", "case", "esac",
    "in", "select", "function", "time", "!", ":", "true", "[", "[[", "]]", "test",
];

/// `sed -n '1,50p' <file>` is a READ, and it is the read this fleet is TOLD to
/// use: bypass-permissions sessions are instructed to "read files with cat,
/// head, or sed -n". `sed` is absent from `READ_ONLY_VERBS` on purpose, since
/// `sed -i` authors — so the most-instructed read idiom fell through to the
/// mtime gate and could mint an inferred edit claim on a file the session only
/// read, which is AMUX-2841's mechanism ("a Bash command that merely NAMED a
/// path"). Measured 2026-08-28 before the fix: `sed -n '1,50p' foo.rs`
/// classified as a potential write, exactly like `sed -i`.
///
/// Read-only requires `-n` PRESENT and every write route ABSENT. `-n` is
/// REQUIRED rather than assumed, so a bare `sed 's/a/b/' f` keeps today's
/// conservative treatment; anything unrecognized still falls through to
/// authored, so no real write loses its attribution — the direction this must
/// never get wrong.
/// Split on whitespace, but treat a quoted span as one token.
///
/// Only good enough for counting operands: it does not resolve escapes or nested
/// quoting, and it does not need to. Anything it gets wrong lands on "there is an
/// operand", which is the conservative side.
fn quote_aware_tokens(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in seg.chars() {
        match quote {
            Some(q) => {
                cur.push(c);
                if c == q {
                    quote = None;
                }
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                cur.push(c);
            }
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn sed_is_pure_read(seg: &str) -> bool {
    let mut saw_n = false;
    // A SED WITH NO FILE OPERAND CANNOT REACH A FILE (AMUX-2841's third specimen,
    // 2026-09-04). `... | sed 's/^/x/'` reads stdin and writes stdout. The `-n`
    // requirement below is right for `sed 's/a/b/' notes.md`, which NAMES a file,
    // and wrong for a stream filter, which names none — and the wrong half claimed
    // board_drive.rs off a peer's concurrent commit, through the pipeline
    // `git show HEAD:...board_drive.rs | grep -c ... | sed 's/^/  n: /'`, where the
    // first two segments classify as reads and the third decided the command.
    //
    // Operand counting, not flag counting: `-e` and `-f` CONSUME the next token
    // (the script, and a script FILE), so a bare token after them is an operand
    // rather than the script. With neither, the first bare token IS the script.
    // `-i` still refuses regardless, and `-i` cannot occur without an operand
    // anyway; `/w` still refuses, since it writes with no shell redirection.
    // QUOTE-AWARE TOKENS. `split_whitespace` tears `'s/^/  n: /'` into three
    // tokens and the last two counted as file operands, which put the specimen
    // back where it started. A quoted span is ONE token: keeping it whole also
    // keeps a quoted FILENAME (`sed -n 'p' 'my file.txt'`) countable as the
    // operand it is, which dropping quoted spans entirely would have lost — the
    // unsafe direction.
    let toks = quote_aware_tokens(seg);
    let mut operands = 0usize;
    let mut script_taken = false;
    let mut expect_arg = false;
    for tok in toks.iter().skip(1).map(String::as_str) {
        if expect_arg {
            expect_arg = false;
            script_taken = true;
            continue;
        }
        if tok == "-e" || tok == "-f" || tok == "--expression" || tok == "--file" {
            expect_arg = true;
            continue;
        }
        if tok.starts_with("-e") || tok.starts_with("-f") {
            script_taken = true; // attached form, e.g. -e's/a/b/'
            continue;
        }
        if tok.starts_with('-') {
            continue;
        }
        if script_taken {
            operands += 1;
        } else {
            script_taken = true;
        }
    }
    let stream_only = operands == 0;
    for tok in seg.split_whitespace().skip(1) {
        if tok == "--in-place" || tok.starts_with("--in-place=") {
            return false;
        }
        if tok.starts_with("--") {
            continue;
        }
        if let Some(flags) = tok.strip_prefix('-') {
            // A SHORT-FLAG CLUSTER carries both letters: `-ni` is in-place AND
            // quiet, so finding `n` must never license an `i` sitting beside
            // it. `-i.bak` lands here too, since the suffix rides in the same
            // token.
            if flags.contains('i') {
                return false;
            }
            if flags.contains('n') {
                saw_n = true;
            }
        }
    }
    // `s/a/b/w out` and `/re/w out` write a file with no shell redirection at
    // all, so `has_output_redirection` cannot see them. Matched loosely on
    // purpose: a path containing `/w` costs an unnecessary authored record,
    // which is the over-warning direction this file already prefers.
    if seg.contains("/w") || seg.contains("/W") {
        return false;
    }
    // Every write route is ruled out above. With no file operand there is nothing
    // left for sed to write to, so `-n` is not required to call it a read.
    stream_only || saw_n
}

/// MG-1484: is this command a RESTORE and nothing else? True when every
/// segment is a read, a git read, or a `git checkout`/`git restore` — the two
/// verbs that write bytes equal to a committed ref rather than authoring
/// anything — with no output redirection and at least one restore segment.
/// A mixed command (`git checkout origin/main -- f && sed -i … f`) is NOT a
/// restore: the sed authored content, so the record must read authored.
/// Conservative both ways: anything unrecognized falls through to authored,
/// which at worst repeats the old (over-warning) behavior.
fn is_restore_only_command(cmd: &str) -> bool {
    if has_output_redirection(cmd) {
        return false;
    }
    let mut saw_restore = false;
    for seg in cmd.split(['|', ';', '&', '\n', '(', ')', '`']) {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        if is_pure_read_command(seg) {
            continue;
        }
        let Some(tok) = seg.split_whitespace().next() else {
            return false;
        };
        let verb = Path::new(tok)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tok);
        if verb != "git" {
            return false;
        }
        let mut rest = seg.split_whitespace().skip(1);
        let mut sub = None;
        while let Some(t) = rest.next() {
            if t == "-C" || t == "-c" {
                rest.next();
                continue;
            }
            if t.starts_with('-') {
                continue;
            }
            sub = Some(t);
            break;
        }
        match sub {
            Some("checkout") | Some("restore") => saw_restore = true,
            _ => return false,
        }
    }
    saw_restore
}

// ---------------------------------------------------------------------------
// OBSERVED edit records (AF-123)
// ---------------------------------------------------------------------------
//
// 75% of AF-27 blocks (105/140 in the retained log) hit lanes with
// firsthand=0 — and those lanes edit through Bash because bypass-permissions
// sessions are INSTRUCTED to prefer it, so firsthand records are a signal the
// harness itself makes unobtainable for them, then ranks them down for
// lacking (ethos rule 3). The inferred extractor cannot fix this by parsing
// harder: the specimen write was a `python3 - <<'PY'` heredoc rewriting the
// extensionless file `amux`, invisible to a pathlike regex twice over.
//
// So the record is OBSERVED instead of parsed: a Bash hook pair marks t0
// before the command and reports every file whose mtime moved during it.
// The mtime is a fact about the disk, but every concurrent reader can observe
// the same fact. MOS-33 keeps these records as uncertainty, separate from named
// edit claims; they cannot establish any owner or replace a recorded writer.
// AF-746 removes the requester-only fallback too: unclaimed is committable
// with visible cotenants, without turning permission into an authorship claim.

/// Matches the guard's default window; observed rows older than this are
/// pruned at write.
const OBSERVED_WINDOW_S: f64 = 21_600.0;

/// One reported observation: `(realpath, mtime, the Bash window it sat in)`.
///
/// MC-1627 (mixpeek-cicd): attribution here is a time-window heuristic, so it
/// names whoever runs the LONGEST commands. A 15-minute pytest run observes
/// every write any peer made during those 15 minutes and reports them all as
/// its own observations. The window is the discriminator, it exists only in the
/// hook, and until now nothing carried it: the store held a timestamp, so by the
/// time the notice rendered there was nowhere for "14 minutes into a 15-minute
/// command" to have come from.
pub(crate) type ObservedReport = (String, f64, Option<f64>);

/// Windows are kept in a SEPARATE pref key rather than widening the value of
/// the existing one. `observed_edits:<session>` stays `path -> f64` exactly as
/// written today, so every existing row, reader and merge rule is untouched and
/// nothing migrates. A missing entry here reads as "not measured", which is the
/// honest state for every row written before this shipped.
fn observed_window_key(session: &str) -> String {
    format!("observed_windows:{session}")
}
const OBSERVED_MAX_ROWS: usize = 500;

fn observed_key(session: &str) -> String {
    format!("observed_edits:{session}")
}

/// AF-130: an observed record must carry the FILE's write time, not the
/// hook's run time. The PostToolUse hook fires after the WHOLE Bash command,
/// so for the dominant bypass-permissions shape — edit and commit in ONE
/// compound call — a hook-time stamp postdates the commit by construction,
/// and `owner_committed_since` (strictly-newer commit wins) can then NEVER
/// return SettledByOwner for an observed record. The loud AtRisk line fired
/// on correctly-committed work on every such commit, which is how the one
/// notice that must be believed teaches lanes to skim it. So the hook sends
/// the mtime it already read (`{"path": .., "mtime": ..}`), and a bare
/// string row (an older installed hook copy) keeps hook-time — coverage
/// degrades toward over-warning, never toward silence. A future mtime clamps
/// to `now` so a skewed clock cannot mint a record that outlives the window.
pub(crate) fn parse_observed_reports(body: &Value, now: f64) -> Vec<ObservedReport> {
    body.get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| match v {
                    // A BARE STRING is an older installed hook copy. It carries
                    // no window, and `None` must stay distinguishable from a
                    // window of zero: the first says nobody measured, the
                    // second says the command was instantaneous.
                    Value::String(p) => Some((p.clone(), now, None)),
                    Value::Object(_) => {
                        let p = v.get("path").and_then(Value::as_str)?.to_string();
                        let ts = v
                            .get("mtime")
                            .and_then(Value::as_f64)
                            .map(|m| m.min(now))
                            .unwrap_or(now);
                        // MC-1627. Absent on every hook copy older than this,
                        // which is why it is Option rather than defaulted to 0.
                        let window = v
                            .get("window_s")
                            .and_then(Value::as_f64)
                            .filter(|w| w.is_finite() && *w >= 0.0);
                        Some((p, ts, window))
                    }
                    _ => None,
                })
                .filter(|(p, _, _)| !p.trim().is_empty())
                .take(OBSERVED_MAX_ROWS)
                .map(|(p, ts, w)| (realpath(Path::new(&p)), ts, w))
                .collect()
        })
        .unwrap_or_default()
}

/// POST /api/git/observed-edits — the hook's report: `{paths: [..]}` with
/// `X-Amux-Session` naming the lane. Rows are bare paths or
/// `{path, mtime}` objects (see `parse_observed_reports`). Merged
/// newest-wins, pruned by window and row cap, stored in prefs (no migration:
/// rows are small and windowed).
pub async fn observed_edits(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> (StatusCode, axum::Json<Value>) {
    let session = super::alerts::hdr_worker(&headers);
    if session.is_empty() || session == "api-anonymous" {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(
                json!({"error": "X-Amux-Session required — an unattributed observation attributes nothing"}),
            ),
        );
    }
    let now = now_epoch();
    let paths = parse_observed_reports(&body, now);
    if paths.is_empty() {
        return (StatusCode::OK, axum::Json(json!({"ok": true, "stored": 0})));
    }
    // Files a Bash command wrote are kept as versions too
    // (docs/design/universal-versioning.md): a rendered PDF or deck never
    // passes through a file tool.
    super::versions::record_worker_writes(
        paths.iter().map(|(p, _, _)| std::path::PathBuf::from(p)).collect(),
        session.clone(),
        "bash_observed",
    );
    let key = observed_key(&session);
    let n = paths.len();
    let write = state.store.write_async(move |conn| {
        let prior: HashMap<String, f64> = conn
            .query_row("SELECT value FROM prefs WHERE key=?1", [&key], |r| {
                r.get::<_, String>(0)
            })
            .ok()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default();
        let wkey = observed_window_key(&session);
        let prior_windows: HashMap<String, f64> = conn
            .query_row("SELECT value FROM prefs WHERE key=?1", [&wkey], |r| {
                r.get::<_, String>(0)
            })
            .ok()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default();
        let mut merged = prior;
        merged.retain(|_, ts| now - *ts <= OBSERVED_WINDOW_S);
        // MC-1627: the window rides in a parallel map keyed the same way, so
        // the timestamp map above keeps its exact shape and semantics. Only a
        // row whose timestamp actually WINS records its window, or a stale
        // long-window report could relabel a fresh observation as suspect.
        let mut windows: HashMap<String, f64> = prior_windows;
        for (p, ts, w) in paths {
            let slot = merged.entry(p.clone()).or_insert(0.0);
            if ts > *slot {
                *slot = ts;
                match w {
                    Some(w) => {
                        windows.insert(p, w);
                    }
                    // An older hook copy sent no window. REMOVE any stale entry
                    // rather than leaving the previous one attached to a newer
                    // timestamp, which would report a measurement that was
                    // never taken for this observation.
                    None => {
                        windows.remove(&p);
                    }
                }
            }
        }
        // Row cap: drop OLDEST first, never newest — the newest observation
        // is the one the next commit is about.
        if merged.len() > OBSERVED_MAX_ROWS {
            let mut rows: Vec<(String, f64)> = merged.into_iter().collect();
            rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            rows.truncate(OBSERVED_MAX_ROWS);
            merged = rows.into_iter().collect();
        }
        // The window map can only ever describe rows the timestamp map still
        // holds. Pruning to the surviving key set is what keeps it from
        // outliving its subject after a window expiry or a row-cap drop.
        windows.retain(|p, _| merged.contains_key(p));
        conn.execute(
            "INSERT INTO prefs (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            rusqlite::params![key, serde_json::to_string(&merged).unwrap_or_default()],
        )?;
        conn.execute(
            "INSERT INTO prefs (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            rusqlite::params![wkey, serde_json::to_string(&windows).unwrap_or_default()],
        )?;
        Ok(crate::db::WriteOutcome {
            applied: true,
            events: vec![],
        })
    });
    match write.await {
        Ok(_) => (StatusCode::OK, axum::Json(json!({"ok": true, "stored": n}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": e.to_string()})),
        ),
    }
}

/// The Bash-window length each of a session's observations sat in (MC-1627).
///
/// Not filtered by age: it is keyed by the same paths as `load_observed`, and
/// the writer already prunes it to that key set. An entry with no counterpart
/// there is simply never looked up.
fn load_observed_windows(conn: &rusqlite::Connection, session: &str) -> HashMap<String, f64> {
    conn.query_row(
        "SELECT value FROM prefs WHERE key=?1",
        [observed_window_key(session)],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|v| serde_json::from_str::<HashMap<String, f64>>(&v).ok())
    .unwrap_or_default()
}

/// Load a session's observed records inside the window.
fn load_observed(conn: &rusqlite::Connection, session: &str, window: f64) -> HashMap<String, f64> {
    let now = now_epoch();
    conn.query_row(
        "SELECT value FROM prefs WHERE key=?1",
        [observed_key(session)],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|v| serde_json::from_str::<HashMap<String, f64>>(&v).ok())
    .map(|m| {
        m.into_iter()
            .filter(|(_, ts)| now - *ts <= window)
            .collect()
    })
    .unwrap_or_default()
}

/// AC-355's gate bit, pure so it is PINNED: any LIVE blind cotenant forces
/// unclaimed staged paths to BLOCK. "UNKNOWN treated as SAFE" was the whole
/// AC-355 bug, and the 2026-08-21 mutation sweep found this derivation held
/// by nothing — forcing it constant in EITHER direction passed all 1171
/// tests (forcing `false` silently re-opens AC-355). The construction site
/// in `staged_guard_inner` is the one residual unpinned line (a hardcoded
/// constant there would still evade; pinning it needs a liveness seam the
/// endpoint does not yet have).
fn gates_unclaimed(blind_live: &[String]) -> bool {
    !blind_live.is_empty()
}

/// Keep mtime observations separate from evidence of who wrote a path (MOS-33).
/// A Bash window sees every concurrent writer in its cwd; its observer is not
/// the author, regardless of how far the mtime is from a recorded edit.
pub(crate) fn apply_observed(
    inputs: &mut GuardInputs,
    mine_obs: &HashMap<String, f64>,
    theirs_obs: &[(String, HashMap<String, f64>)],
    theirs_windows: &[(String, HashMap<String, f64>)],
) {
    inputs.observed_mine.clone_from(mine_obs);
    inputs.observed_peers.clear();
    inputs.observed_windows.clear();
    for (observer, paths) in theirs_obs {
        for (path, ts) in paths {
            inputs
                .observed_peers
                .entry(path.clone())
                .or_default()
                .insert(observer.clone(), *ts);
        }
    }
    // MC-1627. Keyed exactly like the map above, and deliberately NOT defaulted:
    // a path absent here was reported by a hook copy that sends no window, and
    // rendering that as 0 would claim an instantaneous command was measured.
    for (observer, paths) in theirs_windows {
        for (path, w) in paths {
            if inputs
                .observed_peers
                .get(path)
                .is_some_and(|m| m.contains_key(observer))
            {
                inputs
                    .observed_windows
                    .entry(path.clone())
                    .or_default()
                    .insert(observer.clone(), *w);
            }
        }
    }
    // AF-746: observing an mtime never establishes authorship, including for
    // the requester. Unclaimed work remains committable with visible cotenants;
    // permission to commit must not mint an edit record for downstream nudges.
}

/// AMUX-3446: the committer's own firsthand edit CONTENT per file, from their
/// transcript — new_string/content of Edit/Write/MultiEdit/NotebookEdit calls
/// inside the window, concatenated per abs realpath, capped so a rewrite-heavy
/// session cannot balloon a request. This is what staged hunks are accounted
/// against: peer records expire, the committer's own content at commit time
/// does not (you commit right after editing).
fn firsthand_edit_content(
    name: &str,
    since_secs: f64,
    cap_per_file: usize,
) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let Some(jf) = session_jsonl_path(name) else {
        return out;
    };
    let cutoff = now_epoch() - since_secs;
    for e in iter_jsonl_tail(&jf, JSONL_TAIL_BYTES) {
        let Some(ts) = e
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_ts)
        else {
            continue;
        };
        if ts < cutoff {
            continue;
        }
        let Some(content) = e
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for blk in content {
            if blk.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let tool = blk.get("name").and_then(Value::as_str).unwrap_or("");
            if !EDIT_TOOL_NAMES.contains(&tool) {
                continue;
            }
            let inp = blk.get("input");
            let fp = inp
                .and_then(|i| i.get("file_path"))
                .or_else(|| inp.and_then(|i| i.get("notebook_path")))
                .and_then(Value::as_str)
                .unwrap_or("");
            if fp.is_empty() {
                continue;
            }
            let slot = out.entry(realpath(Path::new(fp))).or_default();
            let mut push = |s: &str| {
                if slot.len() < cap_per_file && !s.is_empty() {
                    slot.push('\n');
                    slot.push_str(
                        &s.chars()
                            .take(cap_per_file - slot.len().min(cap_per_file))
                            .collect::<String>(),
                    );
                }
            };
            if let Some(i) = inp {
                if let Some(s) = i.get("new_string").and_then(Value::as_str) {
                    push(s);
                }
                if let Some(s) = i.get("content").and_then(Value::as_str) {
                    push(s);
                }
                if let Some(s) = i.get("new_source").and_then(Value::as_str) {
                    push(s);
                }
                if let Some(edits) = i.get("edits").and_then(Value::as_array) {
                    for ed in edits {
                        if let Some(s) = ed.get("new_string").and_then(Value::as_str) {
                            push(s);
                        }
                    }
                }
            }
        }
    }
    out
}

/// AMUX-3446, the pure half: which staged ADDED lines does the committer's own
/// content NOT contain? Trivial lines (short after trim) are auto-accounted —
/// a bare brace or blank appears everywhere and would drown the signal. A miss
/// here means: on a shared checkout, this staged line is likely a PEER's
/// in-flight hunk riding a per-file `git add` (the 7797e45 sweep shape).
pub(crate) fn unaccounted_added_lines(added: &[String], own_content: &str) -> Vec<String> {
    added
        .iter()
        .map(|l| l.trim())
        .filter(|l| l.len() >= 8)
        .filter(|l| !own_content.contains(*l))
        .map(str::to_string)
        .collect()
}

/// What unaccounted-line accounting can do for one staged path (AF-342).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum LineAccounting {
    /// No firsthand content at all: an entirely shell-edited file. Comparing
    /// would flag every line, so nothing is reported and nothing is claimed.
    /// This arm predates AF-342 and is the original AMUX-3446 behaviour.
    ///
    /// NOTE THE ASYMMETRY, and do not read this arm as "checked and clean"
    /// (amux, reviewing AF-342). `Skip` ignores `peer_claims` entirely, while
    /// `(true, true, true)` exists precisely BECAUSE a peer's claim is when
    /// line detail matters most. That is correct rather than inconsistent:
    /// with no firsthand content there is nothing to compare against, so a
    /// contested path here would return every line as unaccounted and say
    /// nothing true. But this is the arm covering a file written entirely
    /// through the shell, which is the exact shape swept twice on 2026-08-30,
    /// so "we did not look" is the honest reading and "we looked and it was
    /// fine" is not.
    Skip,
    /// Firsthand content EXISTS, and an mtime changed during the committer's
    /// command. Their content record MAY omit a write; the mtime does not say
    /// who made it. That is the general property, not "a shell edit"
    /// (ts-gke's correction on AF-342): a heredoc is one way for a write to
    /// carry no content record, and a codegen step, a `git checkout` and an
    /// editor outside the harness are three more. Whatever produced it, a line
    /// absent from the firsthand content is then equally consistent with "my
    /// own unrecorded write put it there" and "a peer's hunk rode my git add".
    /// The probe cannot separate them, and says so instead of guessing.
    Undecidable,
    /// Firsthand content, and no observed write of mine. A line the committer's
    /// own content cannot account for is then a real anomaly: this is the
    /// 7797e45 peer-hunk shape the check was built for.
    Check,
}

/// AF-342, the pure half so the three-way decision is PINNED rather than held
/// by a control-flow reading. The two `true` arms differ in what they mean and
/// collapsing them is the bug: before this existed, a file with a PARTIAL
/// content record (created with Write, then changed by something that records
/// no content) took the `Check` arm, and every line from the unrecorded write
/// came back as unaccounted. Measured on commit 40fa0ce0: 93 warning lines
/// across three files written entirely by one session, no peer involved.
///
/// `mine_observed` is an mtime, so it is already the general property and not
/// a shell-edit test: it fires for a heredoc, a codegen step or a `git
/// checkout` alike. That generality is deliberate (ts-gke, AF-342) — scoping
/// this to "shell edits" would require the harness and the guard to agree
/// about how edits are made, which is a coupling neither should carry.
///
/// Why the noise matters more than the false positive: partial content records
/// are the NORMAL shape here, and a warning that fires on the normal path is
/// one people learn to scroll past. That is not hypothetical. Twenty minutes
/// after this was filed, ts-gke's 78009d90 swept 87 lines of a peer's
/// in-flight `with_cause` work into a commit about a browser-reaper TTL, past
/// this very warning; `git log -S with_cause` now answers with the wrong
/// commit. The protection is only as good as the odds the warning gets read.
///
/// `peer_claims` is why this takes three arguments rather than two. An observed
/// record is an MTIME MY BASH WINDOW CAUGHT, and on a shared checkout that
/// includes writes I did not make: measured live while building this fix, a
/// peer's `integrations/browser.rs` write landed inside my window and entered
/// MY observed set 59 seconds later (the historical `mine_observed_only` provenance
/// AMUX-3662 exists for). Suppressing on my observed record ALONE would
/// therefore also suppress the one case the check is most useful in. So when a
/// peer also claims the path, the detail stays on: that is exactly when a
/// reader needs to see which lines are not theirs.
/// Does a cotenant have AUTHORED CONTENT at this path, as opposed to merely a
/// record of it? This one line is the whole of AF-342's second iteration, and
/// it lives here rather than inline because inline it was untestable and wrong
/// for a full release: v1 read `inputs.theirs`, any mtime satisfied that, and
/// on a 52-lane shared checkout the noisy arm therefore stayed on everywhere
/// while all four unit cells passed. A mutation putting `theirs` back is the
/// specific regression `peer_content_is_not_peer_mtime` refuses.
pub(crate) fn peer_authored_content(inputs: &GuardInputs, ap: &str) -> bool {
    inputs.theirs_transcript.contains(ap)
}

/// HOW TO VERIFY THIS BY HAND, and the trap in the obvious recipe (AF-342).
///
///   1. Create a mixed path: an Edit/Write, THEN a shell append.
///   2. `git add` it.
///   3. Query POST /api/git/staged-guard for that path.
///
/// RUN STEP 1 AND STEP 3 AS SEPARATE COMMANDS. `mine_observed` is read from the
/// session's own transcript, and a write issued in the SAME tool call as the
/// query is not in the transcript yet when the guard reads it. The mode then
/// falls to `(true, false, _) => Check`, the line comes back unaccounted, and
/// the arm looks inert. A reviewer hit exactly this and came within one report
/// of filing the fix as broken; 20 seconds later, nothing else changed, the
/// same query returned `unaccounted: []` and the undecidable path.
///
/// It has no effect on the real path, where a pre-commit hook runs long after
/// the writes. It only bites a hand-verification that is too fast, which is the
/// most likely way anyone will check this.
pub(crate) fn line_accounting_mode(
    has_firsthand: bool,
    mine_observed: bool,
    peer_claims: bool,
) -> LineAccounting {
    match (has_firsthand, mine_observed, peer_claims) {
        (false, _, _) => LineAccounting::Skip,
        // An observed change may be my shell write; no peer content is recorded.
        (true, true, false) => LineAccounting::Undecidable,
        // A peer claims it too: keep the line detail, noise and all.
        (true, true, true) => LineAccounting::Check,
        (true, false, _) => LineAccounting::Check,
    }
}

/// The production line-check decision and its wire diagnostic travel together,
/// so an observation cannot become an authorship assertion in a second renderer.
fn line_accounting_diagnostic(
    path: &str,
    now: f64,
    has_firsthand: bool,
    observed_at: Option<f64>,
    peer_claims: bool,
) -> (LineAccounting, Option<Value>) {
    let mode = line_accounting_mode(has_firsthand, observed_at.is_some(), peer_claims);
    let diagnostic = if mode == LineAccounting::Undecidable {
        Some(json!({
            "path": path,
            // Legacy key retained for installed hooks; it identifies an mtime,
            // not a write attributed to the requesting session.
            "observed_write_age_s": (now - observed_at.unwrap_or(now)).max(0.0) as i64,
            "provenance": "observed",
            "establishes_ownership": false,
            "why_undecidable": "an mtime change was observed during your command. Its writer is unknown: an unrecorded write may be yours or a concurrent writer's, so your content record may be incomplete. Unaccounted-line accounting cannot separate those cases; recorded ownership evidence is unchanged.",
        }))
    } else {
        None
    };
    (mode, diagnostic)
}

/// AMUX-3128 surfacing half: every INFERRED edit record (a Bash command whose
/// named path moved mtime within slack) is logged so the class stays countable.
/// A future false co-authorship now leaves a trace naming the verb — and if a
/// sweep sees a READ verb here (head/cat/ls...), a reader slipped
/// `is_pure_read_command` and the exclusion list is missing it. Deduped per
/// (session, path basename, verb) for an hour so legit `sed -i` churn cannot spam.
static INFERRED_WARNED: Mutex<Option<HashMap<String, f64>>> = Mutex::new(None);

/// AF-126: the verb of the segment that actually FAILED the read test — the
/// one the WARN's diagnostic sentence is about. Naming the FIRST segment
/// instead put `verb=cd` on 6,173 of 10,722 retained WARN lines (cd is
/// read-only under AEAB-24; a LATER segment wrote), and an operator applying
/// the sentence as written would have concluded ~75% false co-authorship
/// fleet-wide — the number was in a draft card before its author read the
/// function. Returns None for a pure-read command; "redirect" when only the
/// output redirection blocks.
/// Drop heredoc BODIES before any shell tokenising (AMUX-3822).
///
/// A heredoc body is DATA, and this file's tokenisers treat the whole command
/// string as shell. The cost is not hypothetical: `first_blocking_verb` splits
/// on `(`, so a conventional-commit subject written through the form this
/// repo's own CLAUDE.md prescribes —
///
/// ```text
/// cat > /tmp/msg.txt <<'EOF'
/// fix(board-drive): `done` is a resting place, not a debt
/// EOF
/// ```
///
/// — yields a segment beginning `fix`, and the `inferred-edit` WARN then
/// reports `blocked_by=fix` as though it were a shell verb. Four of eight WARNs
/// on 2026-08-28 were the reporter's own commit subjects (`fix`, `feat`,
/// `test`). That field is the one the WARN's own text tells a reader to
/// classify, so the instrument was answering with the reader's prose.
///
/// The opener LINE is kept — `cat > f <<'EOF'` is a real write and must still
/// read as one. Only the body is dropped.
///
/// `<<<` is a herestring, not a heredoc: it has no body and no terminator, so
/// treating it as one would swallow the rest of the command.
fn strip_heredoc_bodies(cmd: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut lines = cmd.lines();
    while let Some(line) = lines.next() {
        out.push(line);
        let Some(delim) = heredoc_delimiter(line) else {
            continue;
        };
        // Skip to the terminator. An UNTERMINATED heredoc consumes the rest,
        // which is correct: everything after the opener is body.
        for body in lines.by_ref() {
            if body.trim() == delim {
                break;
            }
        }
    }
    out.join("\n")
}

/// The delimiter word of a heredoc opener on this line, if any.
fn heredoc_delimiter(line: &str) -> Option<String> {
    let i = line.find("<<")?;
    let rest = &line[i + 2..];
    // `<<<` is a herestring.
    if rest.starts_with('<') {
        return None;
    }
    let rest = rest.strip_prefix('-').unwrap_or(rest).trim_start();
    let (quote, rest) = match rest.chars().next() {
        Some(q @ ('\'' | '"')) => (Some(q), &rest[1..]),
        _ => (None, rest),
    };
    let end = match quote {
        Some(q) => rest.find(q)?,
        None => rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len()),
    };
    let d = &rest[..end];
    (!d.is_empty()).then(|| d.to_string())
}

/// Is `verb` a token this file can actually classify as a READ? (AMUX-3822)
///
/// The `inferred-edit` WARN asks its reader to decide whether `blocked_by` is a
/// READ verb — the case that means a reader was mistaken for a co-author. A
/// token that is in neither vocabulary cannot support that judgement, and
/// saying so is more useful than passing it through as though it were a verb.
fn is_known_read_verb(verb: &str) -> bool {
    READ_ONLY_VERBS.contains(&verb) || GIT_READ_SUBCMDS.contains(&verb)
}

fn first_blocking_verb(cmd: &str) -> Option<String> {
    let cmd = strip_heredoc_bodies(cmd);
    for seg in cmd.split(['|', ';', '&', '\n', '(', ')', '`']) {
        let seg = seg.trim();
        if seg.is_empty() || seg.starts_with('#') {
            continue;
        }
        let Some(tok) = seg.split_whitespace().next() else {
            return Some("?".into());
        };
        let verb = Path::new(tok)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tok)
            .to_string();
        if verb == "git" {
            let mut rest = seg.split_whitespace().skip(1);
            let mut sub = None;
            while let Some(t) = rest.next() {
                if t == "-C" || t == "-c" {
                    rest.next();
                    continue;
                }
                if t.starts_with('-') {
                    continue;
                }
                sub = Some(t);
                break;
            }
            match sub {
                Some(s) if GIT_READ_SUBCMDS.contains(&s) => continue,
                Some(s) => return Some(format!("git-{s}")),
                None => return Some("git".into()),
            }
        }
        if !READ_ONLY_VERBS.contains(&verb.as_str()) {
            return Some(verb);
        }
    }
    if has_output_redirection(&cmd) {
        return Some("redirect".into());
    }
    None
}

/// The three UNTRUSTED fields of the inferred-edit WARN, redacted (AF-343).
///
/// Pure, and extracted for exactly one reason: the leak was never that the
/// redactor was missing. `redact_secrets` already existed and already matched
/// this key family. What was missing was anything that tested whether the log
/// site CALLED it, and a call site inside a `tracing::warn!` is not reachable
/// from a test without a capture harness this crate does not have. That is the
/// same shape as AF-342, where a correct pure function had four passing cells
/// and a one-line untestable derivation shipped inert. So the decision moves
/// into a function a test can call.
pub(crate) fn inferred_warn_fields(
    base: &str,
    verb: &str,
    blocked_by: &str,
) -> (String, String, String) {
    let r = crate::api::session_verbs::redact_secrets;
    (r(base), r(verb), r(blocked_by))
}

/// The verdict the WARN can actually support for a `blocked_by` token (AF-452).
///
/// Extracted from the log site so the arms can be tested. They could not be
/// before, and the first one was wrong for its whole life.
///
/// THE ORDER IS LOAD-BEARING. `first_blocking_verb` `continue`s on a real git
/// read subcommand, so a genuine `git status` can NEVER reach this field. A
/// BARE `status`/`show`/`log`/`blame` token therefore proves the OPPOSITE of
/// what it looks like: it came from quoted DATA tokenised as shell, not from a
/// git invocation. `is_known_read_verb` consults GIT_READ_SUBCMDS and so reads
/// it as a genuine read, which is the upgrade that manufactured the lie.
///
/// Measured 2026-09-03 over 75,758 firings: all 17 `verdict=READ verb` rows
/// ever emitted were this artifact (`blocked_by=status`, on two mixpeek lanes),
/// and each told its reader it was the specimen AMUX-2841 had been parked on
/// since 2026-08-11. Zero real specimens. Same class as AMUX-3822 — quoted data
/// read as shell — arriving through a quoted string instead of a heredoc.
fn inferred_edit_verdict(blocked_by: &str) -> &'static str {
    if GIT_READ_SUBCMDS.contains(&blocked_by) {
        "a BARE git read subcommand — impossible from a real git invocation, which \
         first_blocking_verb skips, so this token came from QUOTED DATA tokenised as \
         shell. NOT a specimen; it is AMUX-3822's defect through a quoted string (AF-452)"
    } else if is_known_read_verb(blocked_by) {
        "READ verb — is_pure_read_command missed a reader, so this record may be minting \
         FALSE co-authorship. This is the specimen AMUX-2841 wants"
    } else if blocked_by == "redirect" {
        "output redirection — a write, the record working as designed"
    } else {
        "NOT a known read verb, and not classifiable from this token alone — treat as \
         unmeasured rather than as a write (AMUX-3822)"
    }
}

fn warn_inferred_edit(session: &str, abs_path: &str, cmd: &str) {
    // Same stripper as `first_blocking_verb` (AMUX-3822): this extractor had
    // the identical defect and produced `verb=persona_tick.json`, a filename.
    let cmd_shell = strip_heredoc_bodies(cmd);
    let verb = cmd_shell
        .split(['|', ';', '&', '\n', '(', ')', '`'])
        .filter_map(|s| s.split_whitespace().next())
        .next()
        .map(|t| {
            Path::new(t)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(t)
        })
        .unwrap_or("?");
    // The segment that FAILED the read test — the sentence below is about
    // THIS one, not the first (AF-126). `verb=` stays for grep continuity.
    let blocked_by = first_blocking_verb(cmd).unwrap_or_else(|| "?".into());
    let base = Path::new(abs_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(abs_path);
    let now = now_epoch();
    let key = format!("{session}\u{1}{base}\u{1}{verb}");
    if let Ok(mut g) = INFERRED_WARNED.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.get(&key).is_some_and(|at| now - at < 3600.0) {
            return;
        }
        m.insert(key, now);
    }
    // CLASSIFY IT HERE RATHER THAN ASKING THE READER TO (AMUX-3822). The old
    // sentence told the reader to decide whether `blocked_by` was a READ verb.
    // That is only answerable if the field holds a verb, and before the heredoc
    // stripper above it often held the reporter's own commit subject — four of
    // eight WARNs on 2026-08-28 read `fix`, `feat`, `test`. Handing someone a
    // field they must interpret, when it can hold something uninterpretable, is
    // the `['s]` shape from AMUX-3816.
    //
    // So the WARN now states the verdict it can support. `unknown` is a real
    // third answer and must stay distinguishable from both others: it means the
    // token is in neither vocabulary, so this row cannot be classified and is
    // not evidence either way.
    let verdict = inferred_edit_verdict(&blocked_by);
    // AF-343: `verb`, `blocked_by` and `base` are TOKENS LIFTED OUT OF A BASH
    // COMMAND, so anything a lane typed can reach this line, and this line goes
    // to a file. Measured before the fix: 192 live-looking `mxp_sk_` secrets in
    // server-rs.log and 454 in its rotation, because a command beginning with
    // `MXPKEY="..."` makes the whole assignment the first token, and the first
    // token is what gets logged as the "verb" (96 WARN lines carried one key).
    //
    // The redactor already existed and already covered this key family; it was
    // simply never applied on this path, and it was private to session_verbs so
    // it could not be. Redacting at the LOG SITE rather than at the extractor is
    // deliberate: it covers every shape a token can take, including the ones
    // nobody has thought of, and it keeps working if the extractor changes.
    let (safe_base, safe_verb, safe_blocked_by) = inferred_warn_fields(base, verb, &blocked_by);
    tracing::warn!(
        target: "staged_guard",
        "[staged-guard/inferred-edit AMUX-3128] session={} path={} verb={} blocked_by={} \
         verdict={} — ownership INFERRED from a bash command, not a firsthand Edit/Write. \
         (AF-126: the first segment's verb is usually `cd` and says nothing.)",
        if session.is_empty() { "(none)" } else { session },
        safe_base,
        safe_verb,
        safe_blocked_by,
        verdict,
    );
}

/// py:19207. `{abs realpath: epoch ts}` of files this session edited inside
/// the window, read from its own JSONL transcript.
///
/// Two provenances, and callers must choose (AMUX-2456): FIRST-HAND is an
/// Edit/Write/MultiEdit `tool_use` naming the file — the transcript says this
/// session wrote it. INFERRED is a Bash command naming a path whose mtime
/// moved within the slack window; that catches `sed -i` and heredocs, but
/// mtime is a SHARED resource on a shared checkout, so it can claim a peer's
/// write. `firsthand_only` drops the inferred half.
fn recent_edit_paths(name: &str, since_secs: f64, firsthand_only: bool) -> EditScan {
    let now = now_epoch();
    let key: EditCacheKey = (name.to_string(), since_secs.to_bits(), firsthand_only);
    if let Ok(g) = EDIT_CACHE.lock() {
        if let Some((at, scan)) = g.as_ref().and_then(|m| m.get(&key)) {
            if now - at < EDIT_CACHE_TTL {
                return scan.clone();
            }
        }
    }
    let mut scan = EditScan::default();
    let slack = env_f64("AMUX_SHELL_WRITE_SLACK", SHELL_WRITE_SLACK_DEFAULT);
    // Base for RELATIVE paths named in shell commands. Python's comment: without
    // it the per-block `except` swallowed a NameError and the shell-write
    // detection was silently inert — shipped and doing nothing.
    let work_hint = session_work_dir(name);
    if let Some(jf) = session_jsonl_path(name) {
        scan.transcript_found = true;
        let cutoff = now - since_secs;
        for e in iter_jsonl_tail(&jf, JSONL_TAIL_BYTES) {
            let Some(ts) = e
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_ts)
            else {
                continue;
            };
            if ts < cutoff {
                continue;
            }
            let Some(content) = e
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for blk in content {
                if blk.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let tool = blk.get("name").and_then(Value::as_str).unwrap_or("");
                if tool == "Bash" {
                    if firsthand_only {
                        continue;
                    }
                    let cmd = blk
                        .get("input")
                        .and_then(|i| i.get("command"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if cmd.is_empty() {
                        continue;
                    }
                    // AMUX-3128: a read-only command (head/ls/cat/grep...) names a
                    // path but writes nothing. The mtime gate below cannot tell a
                    // read from a write, so a PEER's write moving the mtime under
                    // a reader would mint a false co-author. Reads attribute nothing.
                    // AF-550: a path this command only READS (a `cp` source) is
                    // not an edit record, even though the command as a whole
                    // writes. Both carve-outs (pure-read commands, copy sources)
                    // now live in `claimable_path_candidates` so they are
                    // testable at the layer that decides rather than only as
                    // helpers.
                    for cand in claimable_path_candidates(cmd) {
                        let cand = cand.as_str();
                        let abs = if Path::new(cand).is_absolute() {
                            PathBuf::from(cand)
                        } else if work_hint.is_empty() {
                            continue;
                        } else {
                            Path::new(&work_hint).join(cand)
                        };
                        // MTIME IS WHAT KEEPS THIS HONEST: naming a path is not
                        // writing it. `grep x foo.rs` mentions foo.rs and changes
                        // nothing, so a path is only claimed if the file actually
                        // moved while the command ran.
                        let Ok(md) = std::fs::metadata(&abs) else {
                            continue;
                        };
                        if !md.is_file() {
                            continue;
                        }
                        let Some(mt) = md
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs_f64())
                        else {
                            continue;
                        };
                        if (mt - ts).abs() <= slack {
                            let ap = realpath(&abs);
                            if mt > *scan.paths.get(&ap).unwrap_or(&0.0) {
                                warn_inferred_edit(name, &ap, cmd);
                                // Kind follows the latest record (MG-1484).
                                if is_restore_only_command(cmd) {
                                    scan.restores.insert(ap.clone(), mt);
                                } else {
                                    scan.restores.remove(&ap);
                                }
                                scan.paths.insert(ap, mt);
                            }
                        }
                    }
                    continue;
                }
                if !EDIT_TOOL_NAMES.contains(&tool) {
                    continue;
                }
                let inp = blk.get("input");
                let fp = inp
                    .and_then(|i| i.get("file_path"))
                    .or_else(|| inp.and_then(|i| i.get("notebook_path")))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !fp.is_empty() {
                    let rp = realpath(Path::new(fp));
                    // A firsthand Edit after a restore is authored content.
                    scan.restores.remove(&rp);
                    scan.paths.insert(rp, ts);
                }
            }
        }
    }
    if let Ok(mut g) = EDIT_CACHE.lock() {
        g.get_or_insert_with(HashMap::new)
            .insert(key, (now, scan.clone()));
    }
    scan
}

// ---------------------------------------------------------------------------
// Classification — pure, so the FIRING path is testable (ethos rule 7)
// ---------------------------------------------------------------------------

/// Everything the verdict is computed from. Split out so `classify` takes no
/// filesystem, no git and no clock: the tests below fire the BLOCK path
/// directly, because a guard that has never been observed refusing is theatre.
#[derive(Default)]
pub(crate) struct GuardInputs {
    /// abs realpath -> ts, requesting session, both provenances.
    pub mine: HashMap<String, f64>,
    /// abs realpath, requesting session, first-hand only.
    pub mine_firsthand: HashSet<String>,
    /// abs realpath -> (owner session, newest ts), all cotenants.
    pub theirs: HashMap<String, (String, f64)>,
    /// abs realpath, any cotenant, recorded first-hand edits only.
    pub theirs_firsthand: HashSet<String>,
    /// Paths with peer transcript content, used by line accounting and split
    /// risk. Observations never write this set or `theirs_firsthand`.
    pub theirs_transcript: HashSet<String>,
    /// Raw mtime observations retained separately from ownership, including
    /// observations that coincide with (or postdate) a recorded writer.
    pub observed_mine: HashMap<String, f64>,
    pub observed_peers: HashMap<String, BTreeMap<String, f64>>,
    /// path -> observer -> the Bash window that observation sat in (MC-1627).
    /// A path missing here was reported by a hook copy that sends no window,
    /// which is why this is a separate map rather than a widened value: absent
    /// must stay distinguishable from zero.
    pub observed_windows: HashMap<String, BTreeMap<String, f64>>,
    /// abs realpath whose WINNING owner's latest record is a restore
    /// (MG-1484): an edit record without authored content. Drives the
    /// `provenance` field on foreign verdicts so the victim notice never
    /// tells a restorer their work is at risk.
    pub theirs_restore: HashSet<String>,
    /// abs realpath of files with UNSTAGED changes right now.
    pub dirty: HashSet<String>,
    /// Is ANY cotenant invisible to this verdict (transcript unreadable)?
    ///
    /// AC-355's block is scoped to this, on AMUX-2936's own measurement: the
    /// absorption vector IS blind cotenants — an invisible lane cannot produce a
    /// `foreign` row, so its staged work lands in `unclaimed`. With full
    /// attribution, `unclaimed` means something different and much less
    /// dangerous: nobody touched it in the window, most often the committer's
    /// own pre-window or tool-generated work. Blocking that too would add a
    /// blocking class to a guard already refusing ~18/hour, and AMUX-2936 named
    /// exactly that as what gets the guard switched off (ethos rule 3 — a
    /// constraint people cannot live with is one they disable).
    pub blind_cotenant: bool,
}

#[derive(Default)]
pub(crate) struct Verdict {
    /// Exact population classified, including positively claimed paths that
    /// do not appear in a warning bucket. Consumers must not infer ownership
    /// for omitted paths when the request was truncated or undecidable.
    pub classified_paths: Vec<String>,
    pub foreign: Vec<Value>,
    pub shared: Vec<Value>,
    pub unclaimed: Vec<Value>,
    /// Advisory uncertainty, never a named foreign owner or co-author.
    pub observations: Vec<Value>,
    /// A peer's work is being SPLIT by this commit (AF-190).
    ///
    /// One row per (staged file a peer co-edited, that peer's dirty files this
    /// commit leaves behind). It is a hazard about the COMMIT, not about the
    /// tree, and it is the one thing no other check here can see.
    pub split_risk: Vec<Value>,
}

/// How the winning owner's claim to a path arose (MG-1484): `firsthand` (an
/// Edit/Write in their transcript), `inferred` (a Bash command + mtime), or
/// `restore` (a checkout/restore from a committed ref — an edit record with
/// NO authored content, which consumers must not call "work at risk").
fn provenance_of(inp: &GuardInputs, ap: &str) -> &'static str {
    if inp.theirs_restore.contains(ap) {
        "restore"
    } else if inp.theirs_firsthand.contains(ap) {
        "firsthand"
    } else {
        "inferred"
    }
}

/// py:19470-19545. `paths` is (repo-relative, absolute realpath) pairs.
pub(crate) fn classify(
    paths: &[(String, String)],
    now: f64,
    window: f64,
    inp: &GuardInputs,
) -> Verdict {
    let mut v = Verdict::default();
    for (rel, ap) in paths {
        if rel.trim().is_empty() {
            continue;
        }
        v.classified_paths.push(rel.clone());
        let hit = inp.theirs.get(ap);
        let is_dirty = inp.dirty.contains(ap);
        let own_observation = inp.observed_mine.get(ap);
        let peer_observations = inp.observed_peers.get(ap);
        if own_observation.is_some() || peer_observations.is_some_and(|rows| !rows.is_empty()) {
            let observers: Vec<Value> = peer_observations
                .into_iter()
                .flat_map(|rows| rows.iter())
                .map(|(session, ts)| {
                    // MC-1627: the window this observation sat in, so a reader
                    // can tell "saw the write as it happened" from "ran a
                    // 15-minute command and saw everything anyone did in it".
                    // OMITTED when unmeasured rather than rendered as 0: an
                    // absent measurement and an instantaneous command are
                    // different facts, and only one of them is evidence.
                    let win = inp
                        .observed_windows
                        .get(ap)
                        .and_then(|m| m.get(session.as_str()));
                    let mut row = json!({
                        "session": session,
                        "age_secs": (now - ts).max(0.0) as i64,
                    });
                    if let (Some(w), Some(obj)) = (win, row.as_object_mut()) {
                        obj.insert("window_s".into(), json!(*w as i64));
                        obj.insert(
                            "why_window".into(),
                            json!(
                                "this observer's Bash command ran this long; a long \
                                   window sees every concurrent writer, so the longer \
                                   it is the less this names anyone"
                            ),
                        );
                    }
                    row
                })
                .collect();
            v.observations.push(json!({
                "path": rel,
                "mine_age_secs": own_observation.map(|ts| (now - ts).max(0.0) as i64),
                "observers": observers,
                "provenance": "observed",
                "establishes_ownership": false,
                "why": "mtime changed during a Bash command; this records who observed it, not who wrote it. Concurrent readers see the same writes.",
            }));
        }
        // PROVENANCE STRENGTH, not mere presence (AF-19). `mine` includes the
        // INFERRED half, and this branch `continue`s — so an inferred
        // self-claim used to SUPPRESS the block below and downgrade it to a
        // note. Measured on the incident: a staged test file amux had never
        // opened classified `shared` because their `git add` named it while
        // its mtime was moving, and 762e06e swept it. A first-hand peer claim
        // outranks an inferred self-claim; both first-hand or both inferred is
        // still genuinely shared.
        if !inp.mine_firsthand.contains(ap) {
            if let Some((owner, ts)) = hit {
                // AF-27: a first-hand peer claim outranks an INFERRED self-claim,
                // but ownership was RECENCY-BLIND — a peer's stale first-hand edit
                // (measured: 14,355s / 4h old) outranked the committer's OWN edit
                // made 23.8s ago on the same path, blocking a commit whose every
                // staged hunk was the committer's (in_mine=true, in_firsthand=false).
                // The forensic split was decisive: of 405 per-path verdicts, 399 were
                // true positives (no self-record) and only the 6 with a self-record
                // AND a fresher self-edit were wrong. So: if the committer HAS an edit
                // record here and it is NEWER than the peer's, the fresher edit wins —
                // fall through to `shared` (warned, never blocked). The direction the
                // card carried was right ("you commit seconds after editing"); the
                // mechanism was backwards — not "your fresh edit is missing" but "the
                // peer's stale claim wins anyway". The 399 shape (no self-record, or a
                // genuinely fresher peer) still blocks.
                // Block UNLESS the committer's own edit is STRICTLY fresher than
                // the peer's. Ties block, and that is deliberate: the 762e06e sweep
                // (AF-19) is a TIE — the committer's inferred claim there is the
                // peer's own concurrent write caught by the same mtime event, so
                // the two timestamps coincide. Only a clear gap (AF-27's real case:
                // committer 23.8s vs peer 14,355s) proves the committer edited
                // AFTER the peer and owns the current content. No self-record at
                // all (the 399 shape) also blocks.
                // Per-path both sides: inp.mine[ap] is the committer's edit ts to
                // THIS path, ts is the peer's to THIS path (not a set-wide newest —
                // that asymmetry would under-block). Fresher by MORE than the
                // clock-skew margin only; a within-skew lead is a coin toss and blocks.
                let committer_fresher = inp
                    .mine
                    .get(ap)
                    .map(|m| *m > *ts + RECENCY_SKEW_MARGIN_S)
                    .unwrap_or(false);
                if inp.theirs_firsthand.contains(ap) && !committer_fresher {
                    v.foreign.push(json!({
                        "path": rel,
                        "owner": owner,
                        "age_secs": (now - ts).max(0.0) as i64,
                        "provenance": provenance_of(inp, ap),
                        "has_unstaged_changes": is_dirty,
                        // Python emitted "your claim is inferred" here
                        // unconditionally, including when the committer had NO
                        // claim on the path at all — a false statement about
                        // the reader's own work, printed at the moment they are
                        // deciding whether to override. Same verdict, honest
                        // sentence: only say the claim was inferred when there
                        // actually is one (AF-26 applied to its own wording).
                        "why": if inp.mine.contains_key(ap) {
                            "they wrote it (transcript); your claim is inferred".to_string()
                        } else {
                            format!(
                                "they wrote it (transcript); you have no edit record on this path in the last {}m — basis is edit records, not the staged diff",
                                (window / 60.0) as i64
                            )
                        },
                    }));
                    continue;
                }
            }
        }
        if inp.mine.contains_key(ap) {
            if hit.is_some() || is_dirty {
                // `peer` distinguishes the two reasons this fires, which the
                // owner field alone cannot (AF-24): a real co-editor, versus
                // YOUR OWN file that merely has unstaged changes. The renderer
                // said "also edited by session '(unknown)'" for the second
                // case — a phantom co-editor on a solo edit, which is how a
                // real co-edit warning stops being read.
                let row = json!({
                    "path": rel,
                    "owner": hit.map(|(o, _)| o.as_str()).unwrap_or("(unknown)"),
                    "peer": hit.is_some(),
                    "age_secs": hit.map(|(_, ts)| (now - ts).max(0.0) as i64).unwrap_or(0),
                    // The committer's own edit age on this path (AMUX-3436):
                    // what lets a consumer ask owner_committed_since whether
                    // that edit is already settled in HEAD — a settled-mine +
                    // dirty-theirs path is NOT a contest, and telling its
                    // owner to stage per-hunk sends them into a needless
                    // git add -p over zero hunks of their own.
                    "mine_age_secs": inp.mine.get(ap).map(|ts| (now - ts).max(0.0) as i64),
                    // SAY WHERE EACH CLAIM CAME FROM (AMUX-3662). `mine_age_secs`
                    // used to render identically for a write this session
                    // RECORDED and an mtime that merely moved during one of its
                    // Bash commands, and only the peer's side ever carried a
                    // provenance marker. Two claims, same shape, one of them
                    // inferred and no way to tell which — so the equal-age
                    // coincidence gets read in whichever direction the reader
                    // already leans.
                    //
                    // Stated as a fact rather than a verdict: this does not
                    // decide who wrote the file, it says how each side knows.
                    "mine_provenance": if !inp.mine.contains_key(ap) {
                        "none"
                    } else {
                        "transcript"
                    },
                    "their_provenance": if inp.theirs_firsthand.contains(ap) {
                        "transcript"
                    } else if hit.is_some() {
                        provenance_of(inp, ap)
                    } else {
                        "none"
                    },
                    "has_unstaged_changes": is_dirty,
                });
                v.shared.push(row);
            }
            continue;
        }
        if let Some((owner, ts)) = hit {
            v.foreign.push(json!({
                "path": rel,
                "owner": owner,
                "age_secs": (now - ts).max(0.0) as i64,
                "provenance": provenance_of(inp, ap),
                "has_unstaged_changes": is_dirty,
                // WHY, recorded on the verdict (AF-26): a block that says only
                // "edited by X" cannot be told apart from a block that is
                // wrong. The basis is edit RECORDS in a window — this never
                // reads the staged patch — so say that where the reader is.
                "why": format!(
                    "no edit of yours on this path in the last {}m; basis is edit records, not the staged diff",
                    (window / 60.0) as i64
                ),
            }));
            continue;
        }
        // AC-355: UNCLAIMED BLOCKS **WHEN A COTENANT IS INVISIBLE**. It used to warn, on the reasoning that
        // there is "no owner to defer to" — which treated UNKNOWN as SAFE, and
        // that is the whole bug. Staged, and no session can account for it,
        // means someone put it in the shared index and the guard cannot see
        // who; on a shared checkout the likeliest who is a peer whose
        // transcript is unreadable.
        //
        // Measured twice in one day, both PURE sweeps where the committer had
        // no record of the file at all: 7d0e95d took a peer's invariants/
        // checks.rs + monitor.rs, and 6217dc0 — MY OWN commit improving this
        // very guard — took a peer's api/alerts.rs + the amux CLI. The guard
        // warned on both and blocked neither. A guard-improvement commit being
        // itself a sweep is the argument.
        //
        // Emitted as `foreign` rather than a new key on purpose: installed
        // hooks live on checkouts this repo cannot see and block on exactly one
        // thing, `foreign` being non-empty (module docs — the server adapts to
        // the hooks, never the reverse). A new field would be ignored by every
        // hook already on disk, which is the same silence in a new spelling.
        //
        // NOT CLOSED by this, and named so a reader does not over-trust the
        // block: the BOTH-EDITED case. When two sessions edit the same file the
        // shared index holds one blob — whoever `git add`-ed last — and the
        // committer HAS a record for that path, so this never fires while the
        // staged bytes may still be the peer's. That needs content-level
        // detection (staged blob vs the committer's last-written bytes) or
        // per-lane worktrees (MI-4183).
        if !inp.blind_cotenant {
            // Fully-attributed checkout: nobody's, but nobody is hidden either.
            // Stays a warning, as before.
            v.unclaimed
                .push(json!({"path": rel, "has_unstaged_changes": is_dirty}));
            continue;
        }
        v.foreign.push(json!({
            "path": rel,
            "owner": "",
            "age_secs": 0,
            "has_unstaged_changes": is_dirty,
            "why": format!(
                "staged, but NO session has an edit record for it in the last {}m — including \
                 you — AND a cotenant on this checkout is invisible to the guard right now, so \
                 the likeliest owner is the lane we cannot see. Committing it ships their work \
                 under your message. Use AMUX_VERIFIED_SOLO=1 only after reviewing the actual \
                 candidate. A refused pathspec commit discards its temporary index: for a \
                 pathspec retry inspect `git diff HEAD -- {rel}`. For a staged commit, stage \
                 only intended changes first, then inspect `git diff --cached -- {rel}`. \
                 An empty diff is not ownership verification: require the expected path/hunks \
                 and a successful comparison (a missing HEAD or command error is not proof).",
                (window / 60.0) as i64
            ),
        }));
    }
    split_risk(paths, inp, &mut v);
    v
}

/// A COMMIT that cannot compile, from a TREE that can (AF-190).
///
/// THE SPECIMEN: `53ae4b8b` was the tip of `origin/main` and did not build.
/// Staging `api/board.rs` took ~16 lines of a peer's in-flight AMUX-3607 wiring
/// out of the same FILE, including a call to `effective_gate_trail`, which was
/// defined in `db/board_store.rs` and still uncommitted in their tree. The
/// caller's `cargo check` passed and the pre-commit gate passed, both correctly:
/// they check the TREE, which held the peer's definition. Nothing anywhere
/// builds the COMMIT.
///
/// The pathspec rule does not reach this. `git commit -- <paths>` protects
/// against sweeping whole unrelated FILES; the peer's work was in a file the
/// committer was legitimately editing, so file-granular staging takes it whole.
///
/// WHY THIS IS ALMOST FREE: the guard already holds both halves. It knows which
/// staged files a peer co-edited (that is `foreign`/`shared`) and it knows which
/// paths are `dirty`. One cross-reference turns them into the hazard. What it
/// costs is a set intersection over data already in memory.
///
/// IT STATES A FACT, IT DOES NOT POSE A QUESTION, and that is the load-bearing
/// design choice rather than a stylistic one. The guard ALREADY printed the
/// discriminating number for this specimen ("34 insertions / 9 deletions — if
/// that is MORE than you wrote, their work is in it") and its author read past
/// it, because 34 looked about right for the edit they had made. A number
/// matching your expectation is exactly where a check gets skipped. Any remedy
/// that asks the committer to do arithmetic fails the same way.
///
/// SILENT unless a peer who co-edited a STAGED file also has dirty work OUTSIDE
/// the commit. A warning that fires on every commit is one nobody reads, which
/// is how the insertion-count line came to be ignored in the first place.
fn split_risk(paths: &[(String, String)], inp: &GuardInputs, v: &mut Verdict) {
    let staged: HashSet<&String> = paths.iter().map(|(_, ap)| ap).collect();
    // Which peers co-edited something in THIS commit, and which staged file
    // implicated each. Ordered so the output is stable for a test and for a
    // human diffing two runs.
    let mut by_owner: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for (rel, ap) in paths {
        if let Some((owner, _)) = inp.theirs.get(ap) {
            by_owner.entry(owner.as_str()).or_default().push(rel);
        }
    }
    for (owner, staged_rels) in by_owner {
        // The same peer's other work, still dirty, and NOT in this commit.
        let mut left: Vec<&String> = inp
            .theirs
            .iter()
            .filter(|(p, (o, _))| o == owner && inp.dirty.contains(*p) && !staged.contains(p))
            .map(|(p, _)| p)
            .collect();
        if left.is_empty() {
            continue;
        }
        left.sort();
        // AF-414: IS THIS OWNERSHIP CLAIM AUTHORSHIP, OR AN MTIME?
        //
        // Before MOS-33, bare observations entered `inp.theirs`; they now
        // stay separate. A path-specific inferred command record can still
        // lack authored content, so the content discriminator remains needed.
        // The narrower fallback names a possible build hazard without claiming
        // the peer authored the bytes.
        //
        // MEASURED ON ITSELF, 2026-09-02. Committing a frustrations.md entry,
        // this warning announced "amux's work is being cut in half" and named
        // invariants/checks.rs and invariants/monitor.rs as "THEIR files". Both
        // were mine: 368 insertions, 0 deletions, every added item written
        // minutes earlier in that session. The prescribed remedy, "confirm with
        // them", would have sent me to a peer about my own code.
        //
        // BOTH SIDES, because the hazard is a symbol split ACROSS them. Their
        // authored content in the staged half with only an mtime on the left
        // half is not a split of their work, and neither is the reverse.
        let staged_authored = paths
            .iter()
            .any(|(rel, ap)| staged_rels.contains(&rel) && peer_authored_content(inp, ap));
        let left_authored = left.iter().any(|p| peer_authored_content(inp, p));
        let authored = staged_authored && left_authored;
        // DOWNGRADE, NEVER SUPPRESS. The BUILD hazard is real whoever owns the
        // bytes — those files genuinely are dirty and genuinely not in this
        // commit — so the warning stays and only the possessive goes. That is
        // also what the hook's own renderer docstring has always said this is:
        // "a warning about a BUILD, not an assertion that the staged bytes are
        // somebody else's".
        let why = if authored {
            format!(
                "you are committing {} — which '{owner}' co-edited — while {} of THEIR files \
                 are dirty and NOT in this commit. A symbol added on one side may be missing \
                 from the other, so this commit can fail to build even though your tree \
                 compiles: your tree has their uncommitted half and the commit does not. \
                 Nothing else here checks that, because `cargo check` and the pre-commit gate \
                 both build the TREE. Either include their files, or leave their lines out of \
                 yours (`git add -p`), or confirm with them.",
                staged_rels
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                left.len()
            )
        } else {
            format!(
                "you are committing {} while {} other file(s) below are dirty and NOT in this \
                 commit. A symbol added on one side may be missing from the other, so this \
                 commit can fail to build even though your tree compiles: nothing here builds \
                 the COMMIT, only the TREE. The only record linking these paths to '{owner}' \
                 is an mtime, which on a shared checkout is routinely an echo of YOUR OWN \
                 write caught in their Bash window — so this names the files and stops there \
                 rather than calling them that lane's work. Check the paths; do not go ask \
                 '{owner}' on the strength of this line.",
                staged_rels
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                left.len()
            )
        };
        v.split_risk.push(json!({
            "owner": owner,
            "authored": authored,
            "staged": staged_rels,
            "left_dirty": left,
            "why": why,
        }));
    }
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// Every response carries EVERY key python's did, on every path — including
/// the short circuits. A caller reading `d["shared"]` must get `[]`, never
/// `None`; shape-inconsistent returns are how a consumer ends up special-casing
/// one branch and silently mishandling the other.
#[derive(Default)]
struct Envelope {
    verdict: Verdict,
    cotenants: Vec<String>,
    window: f64,
    /// AMUX-3446: staged ADDED lines the committer's own firsthand edit
    /// content cannot account for. The one ownership signal that SURVIVES
    /// record expiry — peer records age out (that is how 7797e45 swept a
    /// peer's table row silently), but the committer's own edit content is
    /// fresh at commit time by construction. Advisory, never blocking: a
    /// shell-edited file has no firsthand content and is skipped entirely,
    /// and a partial Edit+sed workflow can false-positive, so the hook WARNs.
    unaccounted: Vec<Value>,
    /// AF-342: staged paths where unaccounted-line accounting COULD NOT RUN,
    /// because an observed mtime change may come from an unrecorded write by
    /// the committer or a concurrent writer. Published beside
    /// `unaccounted` so an empty list there is readable as "nothing found"
    /// rather than "nothing looked" — the measured/n_considered contract
    /// (AF-320) applied to this probe.
    unaccounted_undecidable: Vec<Value>,
    /// A verdict WAS computed but may UNDER-report: a peer we could not see, a
    /// git call that failed, paths truncated.
    degraded: Vec<String>,
    /// Set when NO verdict was computable. The empty lists are then not "all
    /// clear", and the v2 hook says so out loud rather than exiting 0 silently.
    undecided: Option<String>,
    hook_outdated: bool,
    /// AF-127: the row id of this verdict in guard_verdicts. The v6 hook
    /// carries it in its block marker so the eventual outcome report attaches
    /// to THIS decision by id rather than by a nearest-match guess.
    verdict_id: Option<i64>,
}

impl Envelope {
    fn json(self) -> Value {
        json!({
            "ok": true,
            "classified_paths": self.verdict.classified_paths,
            "foreign": self.verdict.foreign,
            "shared": self.verdict.shared,
            "unclaimed": self.verdict.unclaimed,
            "observations": self.verdict.observations,
            // AF-190. A NEW KEY, not folded into `foreign`, and the reason is
            // the one stated a few lines up in `classify`: installed hooks block
            // on `foreign` being non-empty, and this is a WARNING about a build,
            // not a claim that the staged bytes are somebody else's. Putting it
            // in `foreign` would start blocking commits that are perfectly
            // legitimate. Older hooks ignore the key, which is the correct
            // degradation for an advisory.
            "split_risk": self.verdict.split_risk,
            "unaccounted": self.unaccounted,
            "unaccounted_undecidable": self.unaccounted_undecidable,
            "cotenants": self.cotenants,
            "window_secs": self.window as i64,
            "undecided": self.undecided.is_some(),
            "reason": self.undecided.unwrap_or_default(),
            "degraded": self.degraded,
            "hook_outdated": self.hook_outdated,
            "verdict_id": self.verdict_id,
        })
    }
}

/// Sessions still running a pre-rust hook — the one whose `except: return 0`
/// hid the 405 for the entire cutover. Warned once per session per hour: the
/// hook fires ~1,147 times an hour fleet-wide, and a detector that logs on
/// every call spends the same resource (log volume) as the faults it is
/// hunting (ethos rule 7).
static OUTDATED_WARNED: Mutex<Option<HashMap<String, f64>>> = Mutex::new(None);

/// Is the caller a PRE-RUST git hook, or merely a different modern client?
///
/// `guard_version` alone cannot answer this, and treating it as if it could
/// produced a fleet-wide false warning. `scripts/git-hooks/git-shared-guard.py`
/// is a Claude Code PreToolUse hook — a different component with its own
/// lifecycle — and it POSTs `{session, dir, paths, op: "discard"}` to this
/// endpoint without a `guard_version`. So every lane running a CURRENT git hook
/// (GUARD_VERSION 6) was told hourly that its hook was outdated.
///
/// The remedy the warning prints made it worse rather than merely noisy:
/// "Reinstall: scripts/install-hooks.sh" reinstalls the GIT hooks, which were
/// already current, so a lane following the instruction exactly saw no change
/// and the warning returned within the hour. A warning whose sanctioned remedy
/// cannot satisfy it is the AMUX-2140 shape, and it accused the wrong component
/// besides.
///
/// `op` is the discriminator the payload already carries. A pre-rust hook sends
/// NEITHER field; every modern client sends at least `op`. Keying on that fixes
/// the whole class rather than one client, which matters because the next
/// non-git-hook caller of this endpoint would otherwise join the warning too.
///
/// Measured 2026-08-24 before the fix: 9 distinct (lane, checkout) pairs warned
/// per hour, indefinitely, including this checkout whose hook was byte-identical
/// to the tracked source.
fn hook_is_outdated(guard_version: i64, has_explicit_op: bool) -> bool {
    guard_version < 2 && !has_explicit_op
}

fn warn_outdated_hook(session: &str, dir: &str) {
    let now = now_epoch();
    let key = format!("{session}\u{1}{dir}");
    if let Ok(mut g) = OUTDATED_WARNED.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.get(&key).is_some_and(|at| now - at < 3600.0) {
            return;
        }
        m.insert(key, now);
    }
    tracing::warn!(
        target: "staged_guard",
        "[staged-guard] OUTDATED HOOK: {} in {} sent no guard_version — that hook swallows \
         server errors (`except Exception: return 0`) and printed nothing for the whole \
         405 window. Reinstall: {}",
        if session.is_empty() { "(no session)" } else { session },
        dir,
        outdated_hook_remedy(dir)
    );
}

/// The command that actually reinstalls the guard IN `dir` (AF-156).
///
/// This used to be the constant `scripts/install-hooks.sh`, which is only
/// correct for a caller already inside the amux checkout. Measured 2026-08-27 by
/// amux-frustrations: this checkout emits ZERO of these warnings. All 272 in one
/// day came from lanes under /Users/owner/Dev/mixpeek, where
/// `scripts/install-hooks.sh` does not exist at any path — so 100% of recipients
/// were handed an instruction that cannot resolve. A remedy that cannot be run
/// is worse than none: it reads as actionable and costs the reader the attempt.
/// Ethos rule 3 wants a truthful path forward in every legitimate state.
///
/// `install-hooks.sh <dir>` is the foreign-checkout mode, which by its own header
/// installs the guard and NEVER writes the other repo's `pre-commit`. `dir` is
/// already in the warn line, so the server had the data and was printing a
/// constant beside it.
///
/// Honest in both states: a runnable absolute command when `AMUX_REPO` names the
/// checkout, and a visibly-unfilled placeholder when it does not — never a
/// plausible path that silently resolves to nothing.
pub(crate) fn outdated_hook_remedy(dir: &str) -> String {
    let base = std::env::var("AMUX_REPO")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "<your amux checkout>".to_string());
    format!("{base}/scripts/install-hooks.sh {dir}")
}

/// The HTTP entry point — a REAL commit attempt, so owners get notified.
pub async fn staged_guard(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (StatusCode, Json<Value>) {
    staged_guard_inner(Some(state), headers, body).await
}

/// The verdict itself. `state` is `None` for internal callers that need the
/// ownership classification without being in a commit context.
/// Notifying an owner from it would tell them their file was being swept every
/// time a nudge tick ran — a notice that is false, repeated, and precisely the
/// noise that gets a channel muted (ethos rule 5).
/// What the pre-commit hook SAW staged, per `(session, dir)` (AMUX-3837).
///
/// amux-frustrations demonstrated the mechanism behind the empty commit, and it
/// needs no `--allow-empty`: git decides to proceed and writes the tree AFTER
/// the hooks return, so anything that empties the index during the pre-commit
/// window produces a zero-file commit that reports success. Two lines in a
/// scratch repo reproduce it, confirmed independently here.
///
/// The route in THIS repo is not hypothetical. Sessions share one git index,
/// and our pre-commit window is a full `cargo check --workspace --all-targets`
/// plus clippy: 30 to 90 seconds of exposure per commit, during which a peer's
/// `git reset` or `git restore --staged` lands in the same index.
///
/// So the pair is worth recording. The hook already tells the server what it
/// saw; the commit report already knows what landed. Holding the first lets the
/// second say "the hook saw N files and this commit has none" instead of
/// leaving it to be reconstructed from request-log timestamps, which is what it
/// cost this time.
fn staged_seen_map() -> &'static std::sync::Mutex<std::collections::HashMap<String, (f64, usize)>> {
    static M: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (f64, usize)>>,
    > = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

fn staged_seen_key(session: &str, dir: &str) -> String {
    format!("{}\u{1}{}", session.trim().to_lowercase(), dir.trim())
}

/// Record what the hook saw. Called on every staged-guard POST.
pub fn record_staged_seen(session: &str, dir: &str, count: usize, now: f64) {
    if session.trim().is_empty() || dir.trim().is_empty() {
        return;
    }
    let mut g = staged_seen_map().lock().unwrap_or_else(|e| e.into_inner());
    g.insert(staged_seen_key(session, dir), (now, count));
    // Bounded: one entry per lane per checkout, and a commit's hook-to-report
    // gap is seconds. Anything older than an hour is a lane that has gone away.
    g.retain(|_, (ts, _)| now - *ts < 3600.0);
}

/// How many files the hook saw for this lane's most recent commit attempt in
/// this checkout, if that attempt is recent enough to be the SAME commit.
///
/// `None` where the answer is unknown, never 0: an absent record means the hook
/// did not report (a lane on another machine, a disabled guard, a server that
/// restarted between the two calls), and reporting that as "the hook saw no
/// files" would turn a missing measurement into evidence (ethos rule 4).
pub fn staged_seen(session: &str, dir: &str, now: f64, within_s: f64) -> Option<usize> {
    let g = staged_seen_map().lock().unwrap_or_else(|e| e.into_inner());
    g.get(&staged_seen_key(session, dir))
        .filter(|(ts, _)| now - *ts <= within_s)
        .map(|(_, n)| *n)
}

pub async fn staged_guard_inner(
    state: Option<super::AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (StatusCode, Json<Value>) {
    // Parsed by hand rather than via `Json<T>`: axum's rejection is a
    // PLAIN-TEXT 400, which the hook's `json.loads` throws on — straight into
    // the `except` that started this incident. Every answer from here is JSON.
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let obj = parsed.as_object();
    let get_str = |k: &str| -> String {
        obj.and_then(|o| o.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };

    // Server-verified origin wins over the claimed body session (AMUX-1768).
    let origin = super::alerts::hdr_worker(&headers);
    let session: String = if origin.is_empty() {
        get_str("session")
    } else {
        origin
    }
    .chars()
    .take(64)
    .collect();
    let wd_raw = get_str("dir");
    let op_raw = get_str("op");
    let op: String = {
        if op_raw.is_empty() {
            "commit".into()
        } else {
            op_raw.chars().take(24).collect()
        }
    };
    let guard_version = obj
        .and_then(|o| o.get("guard_version"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let hook_outdated = hook_is_outdated(guard_version, !op_raw.is_empty());
    if hook_outdated {
        warn_outdated_hook(&session, &wd_raw);
    }

    if wd_raw.is_empty() {
        // py:71821 — the one non-200, kept byte-compatible.
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "dir required"})),
        );
    }
    let window = window_secs();
    if !guard_enabled() {
        let mut v = Envelope {
            window,
            hook_outdated,
            ..Default::default()
        }
        .json();
        v["enabled"] = json!(false);
        return (StatusCode::OK, Json(v));
    }

    let raw_paths: Vec<String> = obj
        .and_then(|o| o.get("paths"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    // Hold what the hook saw, for the commit report to compare against
    // (AMUX-3837). Recorded from the RAW paths, before any filtering, because
    // the question is "did the index empty between here and the commit" and the
    // guard's own opinion of those paths is a different question.
    record_staged_seen(&session, &wd_raw, raw_paths.len(), crate::config::now_f64());

    let wd = std::fs::canonicalize(&wd_raw)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| wd_raw.clone());

    let mut degraded: Vec<String> = Vec::new();

    // ---- cotenants, paired by REPO ROOT (AMUX-2337) -----------------------
    let all_dirs: BTreeMap<String, String> = all_session_workdirs();
    if all_dirs.is_empty() {
        // The one genuinely undecidable state: with no session inventory there
        // are no cotenants to compare against, so the verdict would be an
        // empty `foreign` — indistinguishable from "your commit is clean". Say
        // so instead of answering it.
        return (
            StatusCode::OK,
            Json(
                Envelope {
                    window,
                    degraded,
                    hook_outdated,
                    undecided: Some(format!(
                        "no session inventory readable ({}/sessions) — cotenants unknown, so an \
                         empty verdict here means NOTHING was compared",
                        amux_home().display()
                    )),
                    ..Default::default()
                }
                .json(),
            ),
        );
    }
    let wd_root = match repo_root(&wd).await {
        Some(r) => r,
        None => {
            degraded.push(format!(
                "`git -C {wd} rev-parse --show-toplevel` failed — falling back to the raw \
                 directory for cotenant pairing, which misses lanes whose CC_DIR is a \
                 subdirectory of the repo (AMUX-2337)"
            ));
            wd.clone()
        }
    };
    let mut cotenants: Vec<String> = Vec::new();
    for (other, od) in &all_dirs {
        if other == &session {
            continue;
        }
        let root = repo_root(od).await.unwrap_or_else(|| od.clone());
        if root == wd_root {
            cotenants.push(other.clone());
        }
    }

    if cotenants.is_empty() || raw_paths.is_empty() {
        return (
            StatusCode::OK,
            Json(
                Envelope {
                    cotenants,
                    window,
                    degraded,
                    hook_outdated,
                    ..Default::default()
                }
                .json(),
            ),
        );
    }

    let truncated = raw_paths.len() > MAX_PATHS;
    if truncated {
        degraded.push(format!(
            "{} staged paths, only the first {MAX_PATHS} were classified — the remainder are \
             UNGUARDED in this verdict",
            raw_paths.len()
        ));
    }
    let rel_paths: Vec<String> = raw_paths.into_iter().take(MAX_PATHS).collect();

    // ---- unstaged-right-now (AC-297): the working tree is ground truth ----
    let mut dirty: HashSet<String> = HashSet::new();
    match git_out(&wd, &["diff", "--name-only", "-z"]).await {
        Some(out) => {
            for p in out.split('\0').filter(|p| !p.trim().is_empty()) {
                dirty.insert(realpath(&Path::new(&wd).join(p)));
            }
        }
        None => degraded.push(format!(
            "`git -C {wd} diff --name-only` failed — `has_unstaged_changes` is unknown, so \
             co-edit notices may render as NOTE where they should be WARNING"
        )),
    }

    // ---- transcripts (blocking IO, off the async executor) ----------------
    let scan_session = session.clone();
    let scan_cotenants = cotenants.clone();
    let scan = tokio::task::spawn_blocking(move || {
        let mine = if scan_session.is_empty() {
            EditScan::default()
        } else {
            recent_edit_paths(&scan_session, window, false)
        };
        let mine_fh = if scan_session.is_empty() {
            EditScan::default()
        } else {
            recent_edit_paths(&scan_session, window, true)
        };
        let mut theirs: HashMap<String, (String, f64)> = HashMap::new();
        let mut theirs_fh: HashSet<String> = HashSet::new();
        let mut theirs_restore: HashSet<String> = HashSet::new();
        let mut blind: Vec<String> = Vec::new();
        for other in &scan_cotenants {
            let fh = recent_edit_paths(other, window, true);
            if !fh.transcript_found {
                blind.push(other.clone());
            }
            theirs_fh.extend(fh.paths.keys().cloned());
            let full = recent_edit_paths(other, window, false);
            for (p, ts) in &full.paths {
                match theirs.get(p) {
                    Some((_, cur)) if *cur >= *ts => {}
                    _ => {
                        // Provenance follows the WINNING owner (MG-1484).
                        if full.restores.contains_key(p) {
                            theirs_restore.insert(p.clone());
                        } else {
                            theirs_restore.remove(p);
                        }
                        theirs.insert(p.clone(), (other.clone(), *ts));
                    }
                }
            }
        }
        (mine, mine_fh, theirs, theirs_fh, theirs_restore, blind)
    })
    .await;

    let (mine, mine_fh, theirs, theirs_fh, theirs_restore, blind) = match scan {
        Ok(t) => t,
        Err(e) => {
            // NEVER a 500. A 5xx reaches the hook as an exception and the whole
            // point of this file is that an exception there is invisible.
            return (
                StatusCode::OK,
                Json(
                    Envelope {
                        cotenants,
                        window,
                        degraded,
                        hook_outdated,
                        undecided: Some(format!(
                            "transcript scan did not complete ({e}) — nothing was compared"
                        )),
                        ..Default::default()
                    }
                    .json(),
                ),
            );
        }
    };

    if !mine.transcript_found && !session.is_empty() {
        // Not undecided — a missing self-transcript makes the guard STRICTER
        // (nothing is claimed as yours), so the verdict is still safe. But it
        // is the reason a commit can be blocked on your own work, which is
        // exactly the AF-26 false positive, so name it where the operator is.
        degraded.push(format!(
            "no transcript found for '{session}' — none of the staged paths can be claimed as \
             yours, so this verdict is stricter than it should be"
        ));
    }
    // PARTITION THE BLIND BY LIVENESS (AMUX-2936's measurement, acted on).
    // The signal below ran for ~5h and answered the card's question with a
    // number nobody guessed: 881 warnings, dominated by the mixpeek checkout
    // where THIRTY-TWO cotenants are blind on every commit — nearly all of
    // them long-retired project lanes. A warning that fires 32 names at every
    // committer on the busiest repo is alarm fatigue by construction; the one
    // real signal (a LIVE lane whose transcript cannot be read) drowns in it.
    //
    // Liveness is the discriminator because it is checkable without file
    // mtimes (proven unreliable for this exact question earlier tonight:
    // amux-helper's env mtime said 98 days idle while it committed the same
    // day). A RUNNING blind cotenant can be mid-edit right now — that stays
    // the loud case. A STOPPED one can only contribute pre-stop edits inside
    // the window; possible, so it is still disclosed, but compactly and
    // without the per-name klaxon.
    // ABSENT IS NOT BLIND (AMUX-2936, decided 2026-08-15 with amux).
    //
    // `blind` already means exactly one thing: no resolvable transcript. Split
    // on liveness and the two halves are different FACTS, not degrees:
    //
    //   no transcript + RUNNING  -> BLIND. A live lane we cannot see. It may be
    //                               staging work right now, so it gates the
    //                               AC-355 block and stays the loud case.
    //   no transcript + stopped  -> ABSENT. Not a lane the guard cannot see —
    //                               a lane that is not there. No recorded
    //                               activity at all, so there is no invisible
    //                               work for it to hide.
    //
    // THE EXCLUSION KEYS ON "NO RESOLVABLE TRANSCRIPT", never on liveness alone
    // and never on env mtime. A STOPPED lane WITH a transcript is a real
    // cotenant and keeps blocking — its pre-stop staged work is precisely the
    // sweep target AC-355 exists for. Folding this into a "stopped" or
    // "stale-env" flag re-breaks that case, which is why the two are separate
    // verdicts and separate messages.
    //
    // The fact that settled it: amux-helper made every commit on this checkout
    // report PARTIAL forever. Measured — newest commit 2026-07-28 (18 days, by
    // author AND committer date, so no rebase is hiding it), not running, no
    // pane, env file 85 bytes from May 5, no resolvable transcript. AMUX-2936
    // had rejected the env-mtime proxy on the grounds that it "committed to this
    // repo TODAY"; that turned out to be false, so the card was stuck on a fact
    // rather than a judgement.
    let mut blind_live: Vec<String> = Vec::new();
    let mut absent: Vec<String> = Vec::new();
    for b in &blind {
        if crate::api::session_verbs::is_running(b).await {
            blind_live.push(b.clone());
        } else {
            absent.push(b.clone());
        }
    }
    if !absent.is_empty() {
        // Reported, not silent — but as what it is. "Unreadable transcript"
        // invited the reader to imagine hidden work; "no such lane" does not.
        degraded.push(format!(
            "{} cotenant(s) with no recorded activity at all — {} — treated as ABSENT, not \
             blind: not running, no resolvable transcript, so there is no invisible work to \
             hide. These do NOT gate the unattributable-path block.",
            absent.len(),
            absent.join(", ")
        ));
    }
    if !blind_live.is_empty() {
        let blind = &blind_live;
        // The dangerous direction: their edits are invisible, so the verdict
        // UNDER-reports and a sweep of their work would pass silently.
        degraded.push(format!(
            "no transcript for RUNNING cotenant(s) {} — their edits are INVISIBLE to this \
             verdict; an empty result does not clear their files",
            blind.join(", ")
        ));
        // AND SAY SO WHERE IT CAN BE COUNTED (AMUX-2936). Until now this
        // verdict was returned to the hook and nowhere else: the operator saw
        // "PARTIAL — no transcript for cotenant(s) X" on their own terminal and
        // the server recorded nothing, so the rate was unmeasurable from the
        // logs. That is the reason AMUX-2936 could not be decided — its own
        // instruction was "measure the base rate before choosing a design", and
        // the base rate had no trace to measure.
        //
        // It matters more than a missing counter usually would, because this is
        // the ONLY class through which an absorption passes silently. `foreign`
        // already exits 1 and blocks the commit (740 blocks in 40 hours, so the
        // blocking half demonstrably works). A blind cotenant cannot produce a
        // `foreign` row at all — their edits are invisible — so their files land
        // in `unclaimed`, which is explicitly not blockable, and the sweep goes
        // through with a warning nobody is obliged to read.
        //
        // Coverage also DECAYS: a session that has stopped has no live
        // transcript, so every retired lane permanently widens the blind set
        // while the guard keeps answering 200.
        tracing::warn!(
            target: "staged_guard",
            "[staged-guard/AMUX-2936] blind-cotenant verdict for {} in {}: {} invisible ({}), \
             {} staged path(s) — an absorption of THEIR work would pass silently here",
            if session.is_empty() { "(no session)" } else { &session },
            wd_root,
            blind.len(),
            blind.join(","),
            rel_paths.len()
        );
    }

    let now = now_epoch();
    let pairs: Vec<(String, String)> = rel_paths
        .iter()
        .map(|rel| (rel.clone(), realpath(&Path::new(&wd).join(rel))))
        .collect();
    let inputs = GuardInputs {
        mine: mine.paths,
        mine_firsthand: mine_fh.paths.keys().cloned().collect(),
        observed_mine: HashMap::new(),
        observed_peers: HashMap::new(),
        observed_windows: HashMap::new(),
        theirs,
        // Content-accounting and ownership both retain recorded edits only.
        theirs_transcript: theirs_fh.clone(),
        theirs_firsthand: theirs_fh,
        theirs_restore,
        dirty,
        // Live or stopped alike: a stopped lane's PRE-STOP staged work is exactly
        // what gets swept, and the degraded message already admits those edits are
        // invisible. Liveness answers "can they be editing now", which is a
        // different question from "could this staged file be theirs".
        // BLIND only — absent lanes are excluded (see the partition above).
        blind_cotenant: gates_unclaimed(&blind_live),
    };
    // Retain observed mtimes as uncertainty; they cannot name a peer owner.
    let mut inputs = inputs;
    // Hoisted out of the block below because the per-line check further down
    // needs it too (AF-342): "does my own content record for this path have a
    // hole in it" is the question that decides whether the check can
    // discriminate at all, and an observed mtime is how a hole shows up.
    let mut mine_obs: HashMap<String, f64> = HashMap::new();
    if let Some(st) = state.as_ref() {
        if let Ok(conn) = st.store.read() {
            mine_obs = if session.is_empty() {
                HashMap::new()
            } else {
                load_observed(&conn, &session, window)
            };
            let theirs_obs: Vec<(String, HashMap<String, f64>)> = cotenants
                .iter()
                .map(|c| (c.clone(), load_observed(&conn, c, window)))
                .filter(|(_, m)| !m.is_empty())
                .collect();
            let theirs_windows: Vec<(String, HashMap<String, f64>)> = theirs_obs
                .iter()
                .map(|(c, _)| (c.clone(), load_observed_windows(&conn, c)))
                .filter(|(_, m)| !m.is_empty())
                .collect();
            apply_observed(&mut inputs, &mine_obs, &theirs_obs, &theirs_windows);
        }
    }
    let v = classify(&pairs, now, window, &inputs);
    if !v.observations.is_empty() {
        let peer_observations: usize = v
            .observations
            .iter()
            .map(|row| row["observers"].as_array().map_or(0, Vec::len))
            .sum();
        tracing::info!(
            target: "staged_guard",
            session = %session,
            measured = true,
            n_considered = pairs.len(),
            self_observations = v.observations.iter().filter(|row| row["mine_age_secs"].is_number()).count(),
            observed_paths = v.observations.len(),
            peer_observations,
            staged_paths = pairs.len(),
            "[staged-guard/MOS-33] mtime observations retained as uncertainty; observers are not owners"
        );
    }

    // AMUX-3446: account each staged path's ADDED lines against the
    // committer's own firsthand edit content. Skipped entirely for a path
    // with no firsthand content (a shell-edited file would false-positive on
    // every line), and never blocking — but a hit is the one signal that
    // survives peer-record expiry, which is the hole 7797e45 shipped through.
    let mut unaccounted_rows: Vec<Value> = Vec::new();
    let mut unaccounted_undecidable: Vec<Value> = Vec::new();
    if !session.is_empty() {
        let own = tokio::task::spawn_blocking({
            let s = session.clone();
            let w = window;
            move || firsthand_edit_content(&s, w, 400_000)
        })
        .await
        .unwrap_or_default();
        for (rel, ap) in &pairs {
            // AF-342. The Skip arm handles the file with NO content record at
            // all: no firsthand
            // content, no comparison, no false positive. It does not handle the
            // PARTIAL one, which is now the dominant shape: a file gets CREATED
            // with Write, so `own` holds content for it, and is then changed by
            // something that records none (a heredoc, a codegen step, a
            // checkout), so every such line reads as unaccounted.
            //
            // Measured on commit 40fa0ce0: four files written entirely by one
            // session, 93 lines of "matching nothing you edited firsthand"
            // across three of them, zero peer involvement. The docstring on
            // `Envelope::unaccounted` has named this false positive since
            // AMUX-3446 ("a partial Edit+sed workflow can false-positive").
            //
            // An observed record says only that the mtime moved during my
            // command. An unrecorded write could be mine or a concurrent peer's,
            // so the content comparison may be incomplete. Report that uncertainty
            // instead of asserting authorship or silently dropping the path.
            let observed = mine_obs.get(ap);
            // A peer claim gates the line check only when that peer has
            // CONTENT behind it, because content is the only thing the
            // comparison can attribute. Inferred command records alone have
            // no content against which to compare staged lines.
            let peer_claims = peer_authored_content(&inputs, ap);
            let (mode, diagnostic) = line_accounting_diagnostic(
                rel,
                now,
                own.contains_key(ap),
                observed.copied(),
                peer_claims,
            );
            if let Some(row) = diagnostic {
                unaccounted_undecidable.push(row);
            }
            match mode {
                LineAccounting::Skip | LineAccounting::Undecidable => continue,
                LineAccounting::Check => {}
            }
            let Some(content) = own.get(ap) else { continue };
            let Some(diff) = git_out(&wd, &["diff", "--cached", "--unified=0", "--", rel]).await
            else {
                continue;
            };
            let added: Vec<String> = diff
                .lines()
                .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                .map(|l| l[1..].to_string())
                .collect();
            let missing = unaccounted_added_lines(&added, content);
            if missing.is_empty() {
                continue;
            }
            unaccounted_rows.push(json!({
                "path": rel,
                "count": missing.len(),
                "lines": missing.iter().take(5).map(|l| l.chars().take(120).collect::<String>()).collect::<Vec<_>>(),
                "note": "staged ADDED lines matching nothing you edited firsthand in the window — on a shared checkout these are likely a peer's in-flight hunks riding your git add (AMUX-3446; a per-file add stages whatever is in the file). If they are yours via shell edits, proceed; otherwise stage per-hunk (git add -p).",
            }));
        }
    }

    // AF-342, the surfacing half: this suppression must be COUNTABLE, or the
    // next sweep cannot tell "the line check found nothing" from "the line
    // check never ran". If this counter climbs while `unaccounted` stays at
    // zero fleet-wide, the probe has quietly stopped covering the mixed-edit
    // workflow entirely and needs a content record for shell writes, not a
    // wider skip.
    if !unaccounted_undecidable.is_empty() {
        tracing::info!(
            target: "staged_guard",
            session = %session,
            undecidable_paths = unaccounted_undecidable.len(),
            unaccounted_paths = unaccounted_rows.len(),
            "unaccounted-line accounting undecidable on {} path(s): observed mtime changes \
             have unknown writers, so the committer's content record may be incomplete (AF-342)",
            unaccounted_undecidable.len()
        );
    }

    if !v.foreign.is_empty() {
        // BLOCK-TIME FORENSICS (AF-27). A block is the expensive verdict and
        // the only one that was undiagnosable after the fact — by the time
        // anyone looked, the claim set had been recomputed and the trail was
        // gone. Logged AT the decision: what the committer's claim set held,
        // how it was sourced, how old its newest entry was.
        let newest = inputs.mine.values().copied().fold(0.0_f64, f64::max);
        tracing::warn!(
            target: "staged_guard",
            measured = true,
            n_considered = pairs.len(),
            n_review_required = v.foreign.len(),
            candidate_review = "require expected path and nonempty hunks; pathspec retry uses working tree against HEAD",
            // `newest_any`, not `newest` (renamed 2026-08-14). It is the newest entry
            // across the committer's WHOLE claim set, which is NOT what classify()
            // compares — classify uses inputs.mine[path], per-path on both sides. The
            // old name invited exactly that conflation: reading these lines, the margin
            // between a peer's per-path claim and a SET-WIDE newest looked like the
            // decision the code makes, and a reviewer could not tell from the log alone
            // whether an under-block was possible. It was not, but confirming that meant
            // reading the Rust, which is the failure this forensic exists to prevent.
            // mine_age below is the per-path value the comparison actually uses.
            "[staged-guard/AF-27] {} blocked {} in {} — window={}s mine={} (firsthand={}, newest_any={}) \
             cotenants={}; per-path: {}",
            if session.is_empty() { "(no session)" } else { &session },
            op,
            wd_root,
            window as i64,
            inputs.mine.len(),
            inputs.mine_firsthand.len(),
            if newest > 0.0 { format!("{:.1}s ago", now - newest) } else { "none".into() },
            cotenants.len(),
            v.foreign
                .iter()
                .take(8)
                .map(|f| {
                    let rel = f["path"].as_str().unwrap_or("");
                    let ap = realpath(&Path::new(&wd).join(rel));
                    format!(
                        "{rel} in_mine={} in_firsthand={} mine_age={} owner={} age={}s",
                        inputs.mine.contains_key(&ap),
                        inputs.mine_firsthand.contains(&ap),
                        // THE value classify() weighs against the peer's per-path ts.
                        // Without it a reader can only see the set-wide newest_any and
                        // cannot compute the real margin — which is why the 6 defect
                        // verdicts of 2026-08-14 had to be escalated as a question
                        // rather than answered from the log.
                        match inputs.mine.get(&ap) {
                            Some(ts) => format!("{:.1}s", now - ts),
                            None => "absent".into(),
                        },
                        f["owner"].as_str().unwrap_or(""),
                        f["age_secs"].as_i64().unwrap_or(0)
                    )
                })
                .collect::<Vec<_>>()
                .join("; ")
        );

        // TELL THE OWNER, NOT ONLY THE COMMITTER (AMUX-2923).
        //
        // Everything above is addressed to the session doing the absorbing,
        // and that half works — it warned me by name the day this card was
        // filed. The half that does not exist is the mirror: the session whose
        // staged file is about to be swept learns NOTHING, because the guard
        // runs in the committer's process and the victim is not in the room.
        //
        // On 2026-08-11 an e2e change of mine landed inside a peer's commit
        // titled "fix(status): a codex picker reads waiting, not idle". The
        // code survived; the reasoning did not, and proving it was not LOST
        // cost ~10 minutes of archaeology. CLAUDE.md already records the worse
        // version — a peer's commit reverting another agent's uncommitted
        // rewrite of that very file.
        //
        // The server is the only party that can see both sides, and it sees
        // them right here. `steer_enqueue` is the same durable path board_drive
        // uses, so this is the existing messages primitive rather than a new
        // channel (delivered at the owner's next turn boundary, which is the
        // soonest they could act on it anyway).
        if let Some(st) = state.as_ref() {
            let mut by_owner: BTreeMap<String, Vec<(String, i64, String)>> = BTreeMap::new();
            for f in &v.foreign {
                let owner = f["owner"].as_str().unwrap_or("").to_string();
                let path = f["path"].as_str().unwrap_or("").to_string();
                if owner.is_empty() || owner == session || path.is_empty() {
                    continue;
                }
                let age = f["age_secs"].as_i64().unwrap_or(0);
                let prov = f["provenance"].as_str().unwrap_or("inferred").to_string();
                by_owner.entry(owner).or_default().push((path, age, prov));
            }
            for (owner, paths) in by_owner {
                // DEDUPE, because a pre-commit hook fires on every attempt and
                // a session that keeps retrying a blocked commit would
                // otherwise message the owner once per keystroke-adjacent
                // retry. Keyed on (owner, committer, path-set) for an hour.
                let path_names: Vec<String> = paths.iter().map(|(p, _, _)| p.clone()).collect();
                let key = format!("{owner}|{session}|{}", path_names.join(","));
                if !notify_once(&key) {
                    continue;
                }
                // Per path, say whether the owner's work is ALREADY COMMITTED. The
                // notice fires on edit records, which cannot distinguish "edited and
                // committed" from "edited and still staged" — so it used to hand the
                // recipient a `git log` to run every time. Now it runs it for them.
                let mut lines: Vec<String> = Vec::new();
                let mut fates: Vec<PathFate> = Vec::new();
                let mut n_at_risk = 0usize;
                let mut risk_flags: Vec<bool> = Vec::new();
                for (pth, age, prov) in paths.iter().take(10) {
                    let fate = path_fate(&wd, pth, &owner, *age, prov).await;
                    let (line, at_risk) = victim_path_line(pth, &fate, prov, &owner);
                    if at_risk {
                        n_at_risk += 1;
                    }
                    risk_flags.push(at_risk);
                    lines.push(line);
                    fates.push(fate);
                }
                // AF-422: derived by `victim_flags` so the two claims are
                // testable apart from the async emitter. `n_at_risk` stays as
                // the LOGGED count; the verdict reads the pure function.
                let _ = n_at_risk;
                // AF-422: "COMMITTED BY YOU" IS A DIFFERENT CLAIM FROM "NOT AT
                // RISK", and this footer conflated them. `all_settled` is
                // `n_at_risk == 0`, which AbsorbedBy, LandedOnOrigin and
                // NotTheirWork all satisfy — and every one of those means
                // committed by SOMEBODY ELSE, or not yours at all. So a set of
                // purely-absorbed paths produced "EVERY path above is already
                // committed by you", asserting the reader's authorship from the
                // same mtime evidence that produced the alarm it was written to
                // soften. Reported by mixpeek-general on a file whose history
                // holds zero of their commits.
                //
                // Only SettledByOwner supports the possessive.
                let (all_settled, all_mine) = victim_flags(&fates, &risk_flags);
                // AF-130: the victim notice was delivered as a session message
                // and NEVER logged, so `grep -c 'WORK ITSELF is at risk'`
                // returned 0 across the whole retained window — nobody could
                // count how often it fired or how often it was wrong (the
                // reporter said "n=1 because n=1 is what the instrument
                // permits"). WARN when an at-risk line ships (the loud fate
                // must be countable and auditable for false positives), INFO
                // for the all-settled shape.
                if n_at_risk > 0 {
                    tracing::warn!(
                        target: "amux::git_guard", victim = %owner, committer = %session,
                        paths = paths.len(), at_risk = n_at_risk,
                        "victim notice sent: WORK ITSELF is at risk lines included"
                    );
                } else {
                    tracing::info!(
                        target: "amux::git_guard", victim = %owner, committer = %session,
                        paths = paths.len(),
                        "victim notice sent: all paths settled/absorbed/landed"
                    );
                }
                let list = lines.join("\n");
                let more = paths.len().saturating_sub(10);
                let verdict = victim_verdict(all_settled, all_mine);
                let text = format!(
                    "[amux staged-guard] Session `{}` is committing in {} and the staged set \
                     includes {} file(s) {}:\n{}{}\n\n\
                     {}{}{}",
                    session,
                    wd_root,
                    paths.len(),
                    victim_headline(&fates, &owner),
                    list,
                    if more > 0 {
                        format!("\n  … and {more} more")
                    } else {
                        String::new()
                    },
                    victim_body(all_settled),
                    victim_remedy(
                        all_settled,
                        &path_names.first().cloned().unwrap_or_default()
                    ),
                    verdict,
                );
                let _ =
                    crate::api::session_verbs::steer_enqueue(st, &owner, &text, "staged-guard", "")
                        .await;
                tracing::warn!(
                    target: "staged_guard",
                    "[staged-guard/AMUX-2923] notified {owner}: {session} is staging {} of their path(s) in {}",
                    paths.len(), wd_root
                );
            }
        }
    }

    // AF-127: record the verdict as a ROW, not only a log line. The guard
    // logged BLOCK/ALLOW and never what happened next, so a true positive
    // (audited override) and a false positive (reflexive ack) were
    // byte-identical and no guard change could be measured against a
    // false-positive rate. One row per verdict is the denominator; the
    // outcome half is filled by POST /api/git/guard-outcome.
    let mut verdict_id: Option<i64> = None;
    if let Some(st) = state.as_ref() {
        let vk = if v.foreign.is_empty() {
            "allow"
        } else {
            "block"
        };
        let paths_json = serde_json::to_string(
            &v.foreign
                .iter()
                .filter_map(|f| f["path"].as_str())
                .take(40)
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        let mut prov: HashMap<String, i64> = HashMap::new();
        for f in &v.foreign {
            *prov
                .entry(f["provenance"].as_str().unwrap_or("inferred").to_string())
                .or_insert(0) += 1;
        }
        let prov_json = serde_json::to_string(&prov).unwrap_or_default();
        let (n_f, n_s, n_u) = (
            v.foreign.len() as i64,
            v.shared.len() as i64,
            v.unclaimed.len() as i64,
        );
        let (sess_c, dir_c, vk_s) = (session.clone(), wd_root.clone(), vk.to_string());
        let id_slot = std::sync::Arc::new(Mutex::new(None::<i64>));
        let id_w = id_slot.clone();
        let (now_ts, gv) = (now, guard_version);
        // Failure to record must never fail the guard call — the verdict the
        // hook is waiting on is the product; the row is the instrument.
        let _ = st
            .store
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO guard_verdicts (ts, session, dir, verdict, n_foreign, n_shared, \
                     n_unclaimed, paths, provenance, guard_version) \
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    rusqlite::params![
                        now_ts, sess_c, dir_c, vk_s, n_f, n_s, n_u, paths_json, prov_json, gv
                    ],
                )?;
                *id_w.lock().unwrap() = Some(conn.last_insert_rowid());
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await;
        verdict_id = *id_slot.lock().unwrap();
    }

    (
        StatusCode::OK,
        Json(
            Envelope {
                verdict: v,
                cotenants,
                window,
                degraded,
                hook_outdated,
                unaccounted: unaccounted_rows,
                unaccounted_undecidable,
                verdict_id,
                ..Default::default()
            }
            .json(),
        ),
    )
}

/// POST /api/git/guard-outcome — the hook's follow-up report (AF-127): what
/// resolved a block. The one design rule, from amux-frustrations' correction
/// and accepted before a line was written: `proceeded` comes from the
/// DECLARED override (AMUX_VERIFIED_SOLO vs AMUX_ALLOW_FOREIGN — different
/// claims the hook actually saw set), NEVER from correlation. Inferring it
/// from a later commit's shape is the D1 scraper pattern and bundles the two
/// opposite cases this table exists to separate. `trimmed`/`reallowed` are
/// reported by the hook from a direct comparison of the next staged set
/// (basis=observed); aborted is never written at all — it is computed at
/// read time from unresolved-and-old rows (/api/debug/guard-outcomes).
pub async fn guard_outcome(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> (StatusCode, axum::Json<Value>) {
    let session = super::alerts::hdr_worker(&headers);
    if session.is_empty() || session == "api-anonymous" {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(
                json!({"error": "X-Amux-Session required — an unattributed outcome audits nothing"}),
            ),
        );
    }
    let s = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let resolution = s("resolution");
    if !matches!(resolution.as_str(), "proceeded" | "trimmed" | "reallowed") {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error": format!("resolution must be proceeded|trimmed|reallowed, got {resolution:?}"),
            })),
        );
    }
    let override_used = s("override");
    let basis = s("basis");
    // The cell everyone's false-positive rate depends on must be the honestly
    // reported one: a `proceeded` without the declared override is exactly the
    // inference this endpoint exists to refuse.
    if resolution == "proceeded"
        && !matches!(override_used.as_str(), "allow_foreign" | "verified_solo")
    {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error": "proceeded requires override = allow_foreign|verified_solo — \
                          it is the declared claim, not a correlation guess",
            })),
        );
    }
    if !matches!(basis.as_str(), "declared" | "observed") {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(
                json!({"error": "basis must be declared|observed (inferred is server-assigned)"}),
            ),
        );
    }
    let verdict_id = body.get("verdict_id").and_then(Value::as_i64);
    let dir = s("dir");
    if verdict_id.is_none() && dir.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(
                json!({"error": "need verdict_id or dir (for the nearest unresolved block)"}),
            ),
        );
    }
    let elapsed = body.get("elapsed_s").and_then(Value::as_f64);
    let now = now_epoch();
    let (sess_c, res_c, ov_c, basis_c) = (
        session.clone(),
        resolution.clone(),
        override_used.clone(),
        basis.clone(),
    );
    let linked = std::sync::Arc::new(Mutex::new((0usize, String::new())));
    let linked_w = linked.clone();
    let write = state.store.write_async(move |conn| {
        use rusqlite::OptionalExtension;
        let ov: Option<&str> = (!ov_c.is_empty()).then_some(ov_c.as_str());
        // Resolve to an id first (both branches), and only the reporter's own
        // unresolved row — a peer must not be able to close someone else's
        // block. Without an id (marker lost, or the block predates the v6
        // hook) the newest unresolved block for session+dir inside the window
        // is taken, labeled 'nearest' — the one server-assigned inference.
        let (target_id, link): (Option<i64>, &str) = if let Some(id) = verdict_id {
            (
                conn.query_row(
                    // verdict='block' also here: only blocks HAVE outcomes,
                    // and an id from a stale marker must not close an allow
                    // row that happens to share it.
                    "SELECT id FROM guard_verdicts WHERE id=?1 AND session=?2 \
                     AND verdict='block' AND resolution IS NULL",
                    rusqlite::params![id, sess_c],
                    |r| r.get(0),
                )
                .optional()?,
                "marker",
            )
        } else {
            (
                conn.query_row(
                    "SELECT id FROM guard_verdicts WHERE session=?1 AND dir=?2 \
                     AND verdict='block' AND resolution IS NULL AND ts > ?3 \
                     ORDER BY ts DESC LIMIT 1",
                    rusqlite::params![sess_c, dir, now - OBSERVED_WINDOW_S],
                    |r| r.get(0),
                )
                .optional()?,
                "nearest",
            )
        };
        let mut n = 0usize;
        if let Some(tid) = target_id {
            n = conn.execute(
                "UPDATE guard_verdicts SET resolution=?1, override_used=?2, outcome_basis=?3, \
                 outcome_ts=?4, outcome_elapsed_s=?5, outcome_link=?6 WHERE id=?7 AND resolution IS NULL",
                rusqlite::params![res_c, ov, basis_c, now, elapsed, link, tid],
            )?;
            // Close the episode's earlier retry-blocks as 'superseded' —
            // each retry inserts a fresh block row, and leaving them
            // unresolved would inflate the inferred-aborted cell with rows
            // whose episode demonstrably ENDED. Same session, same dir (read
            // off the attached row so the by-id branch needs no dir), older
            // id, inside the window. Labeled inferred: this is bookkeeping
            // derived from the attach, not a report.
            conn.execute(
                "UPDATE guard_verdicts SET resolution='superseded', outcome_basis='inferred', \
                 outcome_ts=?1, outcome_link='episode' \
                 WHERE session=?2 AND dir=(SELECT dir FROM guard_verdicts WHERE id=?3) \
                 AND verdict='block' AND resolution IS NULL AND id < ?3 AND ts > ?4",
                rusqlite::params![now, sess_c, tid, now - OBSERVED_WINDOW_S],
            )?;
        }
        *linked_w.lock().unwrap() = (n, link.to_string());
        Ok(crate::db::WriteOutcome {
            applied: n > 0,
            events: vec![],
        })
    });
    match write.await {
        Ok(_) => {
            let (n, link) = linked.lock().unwrap().clone();
            // Countable at the source (rule 4): every outcome is a log line,
            // so the resolution mix is a grep before it is a query.
            tracing::info!(
                target: "staged_guard",
                "[staged-guard/AF-127] outcome {} (basis={}, override={}) from {} — {} ({} row)",
                resolution, basis,
                if override_used.is_empty() { "-" } else { &override_used },
                session,
                if n > 0 { "attached" } else { "NO OPEN VERDICT MATCHED" },
                link,
            );
            (
                StatusCode::OK,
                axum::Json(json!({
                    "ok": true,
                    "attached": n > 0,
                    "link": link,
                    // n == 0 is a real answer, said plainly: the hook's ledger
                    // records it rather than reading ok:true as attached.
                    "note": if n > 0 { "" } else { "no unresolved block matched — marker stale, or the verdict predates guard_verdicts" },
                })),
            )
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": e.to_string()})),
        ),
    }
}

/// GET /api/debug/guard-outcomes?since_h=24 — the read the card demands: the
/// verdict/outcome mix, computable in both directions from day one. `aborted`
/// is COMPUTED here (unresolved block older than the guard window), never
/// written into a row — the one cell that would otherwise need a sweep.
pub async fn guard_outcomes_debug(
    axum::extract::State(state): axum::extract::State<super::AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> (StatusCode, axum::Json<Value>) {
    let since_h: f64 = q
        .get("since_h")
        .and_then(|v| v.parse().ok())
        .unwrap_or(24.0);
    let now = now_epoch();
    let cutoff = now - since_h * 3600.0;
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(crate::api::measured::unmeasured(
                    json!({"error": e.to_string()}),
                    "the store could not be opened, so no guard verdict was counted",
                )),
            )
        }
    };
    let count = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> i64 {
        conn.query_row(sql, p, |r| r.get(0)).unwrap_or(-1)
    };
    let c = &cutoff as &dyn rusqlite::ToSql;
    let abort_edge = now - OBSERVED_WINDOW_S;
    let a = &abort_edge as &dyn rusqlite::ToSql;
    let mut recent = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT id, ts, session, dir, verdict, n_foreign, resolution, override_used, \
         outcome_basis, outcome_link, outcome_elapsed_s FROM guard_verdicts \
         WHERE ts > ?1 AND verdict='block' ORDER BY ts DESC LIMIT 20",
    ) {
        let rows = st.query_map([cutoff], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, f64>(1)?,
                "session": r.get::<_, String>(2)?,
                "dir": r.get::<_, String>(3)?,
                "verdict": r.get::<_, String>(4)?,
                "n_foreign": r.get::<_, i64>(5)?,
                "resolution": r.get::<_, Option<String>>(6)?,
                "override": r.get::<_, Option<String>>(7)?,
                "basis": r.get::<_, Option<String>>(8)?,
                "link": r.get::<_, Option<String>>(9)?,
                "elapsed_s": r.get::<_, Option<f64>>(10)?,
            }))
        });
        if let Ok(rows) = rows {
            recent = rows.flatten().collect();
        }
    }
    let body = json!({
        "since_h": since_h,
        "verdicts": {
            "allow": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='allow'", &[c]),
            "block": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block'", &[c]),
        },
        "block_outcomes": {
            "proceeded_verified_solo": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block' AND resolution='proceeded' AND override_used='verified_solo'", &[c]),
            "proceeded_allow_foreign": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block' AND resolution='proceeded' AND override_used='allow_foreign'", &[c]),
            "trimmed": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block' AND resolution='trimmed'", &[c]),
            "reallowed": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block' AND resolution='reallowed'", &[c]),
            "superseded": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block' AND resolution='superseded'", &[c]),
            // COMPUTED, labeled with its own uncertainty: no report and
            // past the window. A pending block (recent, unresolved) is a
            // different cell — collapsing them would manufacture aborts
            // out of every block younger than the window.
            "aborted_or_walked_away_inferred": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block' AND resolution IS NULL AND ts < ?2", &[c, a]),
            "pending": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND verdict='block' AND resolution IS NULL AND ts >= ?2", &[c, a]),
        },
        "links": {
            "marker": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND outcome_link='marker'", &[c]),
            "nearest": count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1 AND outcome_link='nearest'", &[c]),
        },
        "recent_blocks": recent,
        "note": "proceeded cells are DECLARED (the committer's own override env var); trimmed/reallowed are hook-OBSERVED staged-set comparisons; aborted is inferred at read time and named so. -1 = query failed, never silently 0.",
    });
    // AF-320 makes the `-1 = query failed` convention machine-readable. That
    // sentinel is in a NOTE, so a reader has to know to look for it; a caller
    // summing the cells gets a plausible number either way. `window_verdicts`
    // is the population every cell above is drawn from, and a negative one
    // means the count itself failed.
    let window_verdicts = count("SELECT COUNT(*) FROM guard_verdicts WHERE ts>?1", &[c]);
    (
        StatusCode::OK,
        axum::Json(if window_verdicts < 0 {
            crate::api::measured::unmeasured(
                body,
                "guard_verdicts could not be counted, so every cell in this report is -1 \
                 or unfounded — the schema is older than this binary expects",
            )
        } else {
            crate::api::measured::measured(body, window_verdicts as usize)
        }),
    )
}

use crate::config::amux_home;

// ---------------------------------------------------------------------------
// Tests — every one of these fires the BLOCK path or a bypass of it. A guard
// whose refusal has never been observed is theatre, and this one has already
// regressed to silence twice (AC-261, then the rust cutover's 405).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// The victim-notice discriminator (2026-08-15). This decides whether a
    /// recipient is told "nothing at risk", so a WRONG `Some` is the dangerous
    /// direction — it tells someone to relax about work that was actually
    /// absorbed. Both directions are asserted against a real git repo, because
    /// the whole function is `git log` behaviour and a mock would only prove the
    /// mock.
    ///
    /// Authorship is the Amux-Session TRAILER, never %an: every lane on this
    /// machine commits as the same person, so %an cannot discriminate at all.
    /// The three-state refinement (amux, 2026-08-15). The first version keyed
    /// only on the VICTIM'S OWN trailer, so an absorption that had already
    /// happened cleanly — bytes safely in HEAD under the absorber's commit —
    /// reported as "NO commit of yours; CHECK THIS ONE". That is a false alarm
    /// on the most common outcome, and it points the reader at recovering work
    /// that was never lost. Absorbed-but-safe and about-to-be-swept need
    /// OPPOSITE responses: one is "record the reasoning on the card", the other
    /// is "your work is at risk".
    #[tokio::test]
    async fn path_fate_separates_absorbed_but_safe_from_genuinely_at_risk() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "Shared Name"]);

        // alice's work, committed by BOB (the absorption that already happened).
        std::fs::write(dir.path().join("absorbed.txt"), "alice wrote this\n").unwrap();
        git(&["add", "absorbed.txt"]);
        git(&["commit", "-q", "-m", "bob's message\n\nAmux-Session: bob"]);

        // SELF-absorption collapses to settled (2026-08-21, fired live): bob's
        // edit record postdating his own commit lands here with who == owner,
        // and "absorbed into <sha> under `bob`" ADDRESSED TO BOB reads as
        // someone having taken work that nobody took. edit_age=0 forces
        // owner_committed_since to miss, which is the live mechanism.
        match path_fate(&d, "absorbed.txt", "bob", 0, "firsthand").await {
            PathFate::SettledByOwner(_) => {}
            other => panic!("your own commit is settled, never an absorption: {other:?}"),
        }

        match path_fate(&d, "absorbed.txt", "alice", 3600, "firsthand").await {
            PathFate::AbsorbedBy(_, who) => assert_eq!(
                who, "bob",
                "must name WHO absorbed it, so the victim knows where the reasoning went"
            ),
            other => panic!("expected AbsorbedBy, got {other:?} — this is the cry-wolf case"),
        }

        // alice's work that is NOT in HEAD: genuinely at risk.
        std::fs::write(dir.path().join("atrisk.txt"), "uncommitted\n").unwrap();
        assert_eq!(
            path_fate(&d, "atrisk.txt", "alice", 3600, "firsthand").await,
            PathFate::AtRisk
        );

        // and a file alice committed herself stays settled.
        std::fs::write(dir.path().join("mine.txt"), "alice\n").unwrap();
        git(&["add", "mine.txt"]);
        git(&["commit", "-q", "-m", "alice\n\nAmux-Session: alice"]);
        assert!(matches!(
            path_fate(&d, "mine.txt", "alice", 3600, "firsthand").await,
            PathFate::SettledByOwner(_)
        ));

        // AMUX-3445, the graft-push shape: backend's work landed on ORIGIN via
        // a dangling commit, local HEAD never advanced, worktree carries the
        // origin bytes. Two identical at-risk warnings fired in one hour on
        // exactly this — both resolving to byte-identical no-ops — because
        // worktree-vs-HEAD reads a landed graft as dirty forever.
        // The base commit is a PEER's: a graft lane never commits locally, so
        // owner_committed_since must miss (a backend-authored base here made
        // the case exit early as SettledByOwner — also calm, but not the arm
        // this test exists to pin).
        std::fs::write(dir.path().join("grafted.txt"), "v1\n").unwrap();
        git(&["add", "grafted.txt"]);
        git(&["commit", "-q", "-m", "base\n\nAmux-Session: alice"]);
        let base = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        std::fs::write(dir.path().join("grafted.txt"), "landed v2\n").unwrap();
        git(&["add", "grafted.txt"]);
        git(&["commit", "-q", "-m", "graft\n\nAmux-Session: backend"]);
        let graft = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        git(&["update-ref", "refs/remotes/origin/main", &graft]);
        git(&["reset", "-q", "--hard", &base]);
        // AF-421: THE TRAP ARM NOW STAGES, because backend's real case did.
        //
        // This arm used to rely on `reset --hard` leaving the index at v1 and
        // call that "the pre-graft blob". It is — but it is there because
        // NOTHING IS STAGED, not because anyone staged a stale copy, and those
        // two are different states that `--cached vs origin` cannot separate.
        // The amendment's own commit message (33b92a51) says which one backend
        // measured: "worktree == origin while the STAGED blob sat 44 lines
        // behind (a pre-graft copy) ... the commit takes the STAGED blob".
        //
        // The unstaged reading made this arm assert a hazard that no commit
        // shape can produce. `git commit` omits an unstaged path; `git commit
        // -a` stages the worktree, which IS origin's content; and graft-push
        // builds a PRIVATE index (`GIT_INDEX_FILE`, `read-tree origin/main`)
        // taking each named path's blob from the COMMIT via
        // `git rev-parse "$SHA:$p"` — it never reads the shared index at all.
        // Verified in mixpeek's scripts/graft-push.sh; the leg-13 comment there
        // states the same property, which is why a peer's WIP cannot reach
        // origin. Reported by mixpeek-general, whose checkout had 176 landed,
        // unstaged paths reading "your WORK is at risk" against 5 receipts.
        //
        // So: stage a blob that differs from BOTH head and origin, which is
        // backend's measured state, and the trap keeps biting exactly where the
        // amendment intended.
        std::fs::write(
            dir.path().join("grafted.txt"),
            "pre-graft copy, 44 lines behind\n",
        )
        .unwrap();
        git(&["add", "grafted.txt"]);
        std::fs::write(dir.path().join("grafted.txt"), "landed v2\n").unwrap();
        assert_eq!(
            path_fate(&d, "grafted.txt", "backend", 3600, "firsthand").await,
            PathFate::AtRisk,
            "stale staged blob under origin-identical worktree is the revert-in-waiting"
        );
        // Receipt only when BOTH trees match origin: stage the origin bytes.
        git(&["add", "grafted.txt"]);
        match path_fate(&d, "grafted.txt", "backend", 3600, "firsthand").await {
            PathFate::LandedOnOrigin(sha) => {
                assert!(!sha.is_empty(), "the receipt must carry origin's sha")
            }
            other => panic!("bytes identical to origin in BOTH trees cannot be at risk: {other:?}"),
        }
        // Control: worktree differing from BOTH HEAD and origin is the real
        // at-risk case, and it must stay loud.
        std::fs::write(dir.path().join("grafted.txt"), "novel v3, uncommitted\n").unwrap();
        assert_eq!(
            path_fate(&d, "grafted.txt", "backend", 0, "firsthand").await,
            PathFate::AtRisk
        );
    }

    /// AF-444, reported by mixpeek-cicd: answer the question instead of
    /// assigning it.
    ///
    /// They got the hedged absorption notice three times in one day on three
    /// different shas, all peers' appends to FRUSTRATIONS.md, and cleared each
    /// one by running `git log`, reading the Amux-Session trailer, and seeing a
    /// peer's name. The notice already HAD that name — `who` comes from the
    /// trailer, not from the mtime — so it was asking readers to re-derive its
    /// own input.
    #[test]
    fn an_absorption_whose_trailer_names_a_peer_says_so_instead_of_asking() {
        let fate = PathFate::AbsorbedBy("9394ee7".into(), "mixpeek-funnel".into());
        let (line, at_risk) =
            victim_path_line("FRUSTRATIONS.md", &fate, "observed", "mixpeek-cicd");
        assert!(!at_risk, "an absorption is never lost work: {line}");
        assert!(
            line.contains("mixpeek-funnel"),
            "name the real author: {line}"
        );
        assert!(
            line.contains("Amux-Session trailer"),
            "say WHERE that name came from: {line}"
        );
        assert!(line.contains("9394ee7"), "name the commit: {line}");
        assert!(
            line.contains("not by you"),
            "state the conclusion the reader was deriving: {line}"
        );
        assert!(
            !line.contains("Check whether you actually wrote this"),
            "the whole point is that it no longer assigns that check: {line}"
        );

        // THE CASE IT MUST NOT SWALLOW, which mixpeek-cicd raised and their own
        // proposed wording ("almost certainly not yours; nothing to do") would
        // have. `observed` does NOT mean "you did not write it": it is exactly
        // what a Bash-authored edit produces, and `cat >> FRUSTRATIONS.md` is
        // how that file is normally written here. So the line must still name
        // the one condition under which it IS theirs.
        assert!(
            line.contains("shell command"),
            "must name the condition that makes it theirs after all: {line}"
        );
        assert!(
            line.contains("worth putting on the card"),
            "and say what to do in that case: {line}"
        );

        // CONTROL 1: the trailer AGREES with the recipient. Nothing can be
        // ruled out, so the hedged form must survive — a downgrade here would
        // tell someone their own absorbed work was not theirs.
        let (same, _) = victim_path_line("FRUSTRATIONS.md", &fate, "observed", "mixpeek-funnel");
        assert!(
            same.contains("Check whether you actually wrote this"),
            "trailer == recipient cannot be downgraded: {same}"
        );

        // CONTROL 2: an UNTRAILERED commit names nobody, so there is no
        // disagreement to report and the hedged form must survive.
        let untrailered = PathFate::AbsorbedBy("9394ee7".into(), "(untrailered)".into());
        let (unt, _) =
            victim_path_line("FRUSTRATIONS.md", &untrailered, "observed", "mixpeek-cicd");
        assert!(
            unt.contains("Check whether you actually wrote this"),
            "an untrailered commit proves nothing about authorship: {unt}"
        );

        // CONTROL 3: a FIRSTHAND claim is a recorded edit, not an mtime, so the
        // reasoning genuinely is the reader's to record and this must not fire.
        let (first, _) = victim_path_line("FRUSTRATIONS.md", &fate, "firsthand", "mixpeek-cicd");
        assert!(
            first.contains("record the REASONING"),
            "a recorded edit keeps the original prompt: {first}"
        );
    }

    /// AF-422: the ABSORPTION arm reads provenance, like the at-risk arms have
    /// since AMUX-3778.
    ///
    /// mixpeek-general received both forms from this emitter within an hour:
    /// the at-risk arm correctly noted "your claim here is OBSERVED ... not a
    /// recorded edit", and the absorption arm on
    /// server/infra/gke/chart/templates/_helpers.tpl said only "absorbed into
    /// 3cb19fde1b under byo-ray; your CODE is safe, record the REASONING on the
    /// card". Their claim was `observed`. There was no reasoning to record.
    #[test]
    fn absorption_does_not_ask_you_to_record_reasoning_you_never_wrote() {
        let fate = PathFate::AbsorbedBy("3cb19fd".into(), "byo-ray".into());

        // THE SPECIMEN: an mtime claim. Still absorbed, still not at risk, but
        // it must not send the reader to document work they may not have done.
        // owner == the trailer's name, so the AF-439 disagreement arm below does
        // NOT fire and this keeps exercising the arm it was written for: when
        // the trailer agrees with the recipient, nothing can be ruled out and
        // the hedged text is the honest one.
        let (line, at_risk) = victim_path_line("_helpers.tpl", &fate, "observed", "byo-ray");
        assert!(!at_risk, "absorption is not lost work, in any arm: {line}");
        assert!(
            line.contains("absorbed into 3cb19fd"),
            "still says what happened: {line}"
        );
        assert!(
            !line.contains("record the REASONING"),
            "an mtime claim must not presume reasoning: {line}"
        );
        assert!(
            line.contains("OBSERVED"),
            "say what the claim actually is: {line}"
        );

        // A RESTORE carries no authored content at all (MG-1484), so it is even
        // more certain there is nothing to record.
        let (line, at_risk) = victim_path_line("_helpers.tpl", &fate, "restore", "me");
        assert!(!at_risk);
        assert!(line.contains("RESTORE"), "{line}");
        assert!(!line.contains("record the REASONING"), "{line}");

        // CONTROL, and the reason this is a fix rather than a mute: a
        // TRANSCRIPT-backed claim is a real absorption — the reader did write
        // bytes and a peer committed them — and it must still say so. This is
        // also why AF-420's `owner_never_wrote` is the WRONG gate here: a real
        // absorption has no commit of theirs either, by definition.
        let (line, at_risk) = victim_path_line("_helpers.tpl", &fate, "firsthand", "me");
        assert!(!at_risk);
        assert!(
            line.contains("record the REASONING on the card"),
            "a real absorption still strands reasoning and must say so: {line}"
        );
        assert!(!line.contains("OBSERVED"), "{line}");
    }

    /// AF-422: the closing line must not claim authorship it cannot support.
    #[test]
    fn the_notice_only_says_committed_by_you_when_every_path_actually_is() {
        // All SettledByOwner: the possessive is earned.
        let mine = victim_verdict(true, true);
        assert!(mine.contains("already committed by you"), "{mine}");

        // THE REPORTED BUG: nothing at risk, but not all of it is theirs —
        // absorbed under a peer, landed on origin, or never written by them.
        let theirs = victim_verdict(true, false);
        assert!(
            !theirs.contains("committed by you"),
            "must not claim authorship from an edit record: {theirs}"
        );
        assert!(
            theirs.contains("NOT all yours"),
            "say whose they are instead: {theirs}"
        );
        assert!(
            theirs.contains("Nothing here needs reconciling"),
            "still tell them there is no action, or the softening is lost: {theirs}"
        );

        // CONTROL: a genuinely at-risk path still gets the reconcile line, and
        // `all_mine` must not be able to suppress it. Without this cell, wiring
        // the possessive to `all_mine` alone would pass everything above.
        for all_mine in [true, false] {
            let risky = victim_verdict(false, all_mine);
            assert!(risky.contains("that is the one to reconcile"), "{risky}");
            assert!(!risky.contains("almost certainly noise"), "{risky}");
        }
    }

    /// AF-420, mixpeek-general: the mirror told them their WORK was at risk about
    /// a tailspin iconik daily tick they had never opened. The local hook has
    /// asked "has this session ever written this path" since MC-1561; the mirror
    /// AF-422's OTHER ARM, which the card asked for and nothing held.
    ///
    /// `scripts/mutate.sh survey` found both of these surviving the whole
    /// git_guard suite: `n_at_risk == 0` flipped to `>= 0`, and `all_mine`'s
    /// `.all()` flipped to `.any()`. The first deletes the loud notice
    /// entirely; the second restores the exact possessive
    /// ("EVERY path above is already committed by you") that this card exists
    /// to remove. Both passed, on a fix whose quiet arm was carefully pinned.
    #[test]
    fn the_loud_mirror_notice_stays_loud_when_any_path_is_at_risk() {
        let fates = vec![PathFate::SettledByOwner("abc1234".into()), PathFate::AtRisk];
        let (all_settled, all_mine) = victim_flags(&fates, &[false, true]);
        assert!(
            !all_settled,
            "one at-risk path must defeat the settled verdict"
        );
        assert!(
            !all_mine,
            "a set containing AtRisk is not all the reader's own work"
        );
        // And the control: with nothing at risk it IS the quiet form, or the
        // assertion above would pass on a function that always says "loud".
        let (settled2, _) = victim_flags(&fates, &[false, false]);
        assert!(settled2, "with no at-risk flags the verdict must go quiet");
    }

    /// The possessive needs EVERY path to be the reader's own commit. One
    /// settled path among absorbed ones must not license "committed by you" —
    /// AbsorbedBy, LandedOnOrigin and NotTheirWork all mean committed by
    /// somebody else, or not the reader's at all.
    #[test]
    fn one_settled_path_among_absorbed_ones_does_not_license_the_possessive() {
        let mixed = vec![
            PathFate::SettledByOwner("abc1234".into()),
            PathFate::AbsorbedBy("def5678".into(), "byo-ray".into()),
            PathFate::NotTheirWork(vec!["ts-gke".into()]),
        ];
        let (all_settled, all_mine) = victim_flags(&mixed, &[false, false, false]);
        assert!(all_settled, "none of these three is at risk");
        assert!(
            !all_mine,
            "only SettledByOwner supports the possessive — this is the mixpeek-general \
             report, where the file's history held zero of their commits"
        );
        // The control: all-settled DOES license it, or the assertion is vacuous.
        let mine = vec![
            PathFate::SettledByOwner("abc1234".into()),
            PathFate::SettledByOwner("def5678".into()),
        ];
        assert!(
            victim_flags(&mine, &[false, false]).1,
            "all-SettledByOwner is the reader's own"
        );
    }

    /// A SETTLED NOTICE MUST NOT PRESCRIBE A CHECK ITS OWN VERDICT RETRACTS
    /// (AF-505).
    ///
    /// The body was unconditional: "If those are edits you had staged or in
    /// flight…", then "Check with: git log -2 --stat", then "If your work was
    /// absorbed, do not rewrite shared history…", and only THEN the verdict,
    /// which for a settled set reads "Nothing here needs reconciling."
    ///
    /// Measured across both server logs: 154 notices, 69 of them (45%) carrying
    /// `all paths settled/absorbed/landed`. Every one told its reader to run a
    /// check before telling them nothing was at risk. Two lanes paid it
    /// repeatedly in one day and every instance came back "nothing to reconcile".
    ///
    /// Same shape as AF-428's generated-file carve-out: a caveat placed UNDER a
    /// command is read after the command.
    #[test]
    fn a_settled_victim_notice_asks_for_no_check() {
        let body = victim_body(true);
        let remedy = victim_remedy(true, "src/x.rs");
        assert!(
            remedy.is_empty(),
            "a settled set must get no remedy block; it was told to run git log and \
             then told nothing was at risk: {remedy:?}"
        );
        assert!(
            !body.contains("may land under THEIR commit message"),
            "the settled body must not open with the at-risk framing: {body:?}"
        );
        assert!(
            body.contains("edit record is not authorship"),
            "it must still say WHY it fired, or it is a notice with no content: {body:?}"
        );
    }

    /// THE DIRECTION THAT MUST NEVER GET QUIETER. Everything above is a
    /// suppression, so the unsettled arm needs its own cell: a set with real
    /// risk keeps the framing, the command, and the do-not-rewrite instruction.
    #[test]
    fn an_at_risk_victim_notice_keeps_its_remedy() {
        let body = victim_body(false);
        let remedy = victim_remedy(false, "src/x.rs");
        assert!(
            body.contains("may land under THEIR commit message"),
            "the at-risk framing is the point of the notice: {body:?}"
        );
        assert!(
            remedy.contains("git log -2 --stat -- src/x.rs"),
            "the check must name the actual path, not a placeholder: {remedy:?}"
        );
        assert!(
            remedy.contains("do not rewrite shared history"),
            "the remedy must keep the instruction that stops the worse repair: {remedy:?}"
        );
    }

    /// The two arms must not be the same string, or the split is decorative.
    #[test]
    fn the_two_victim_bodies_actually_differ() {
        assert_ne!(victim_body(true), victim_body(false));
        assert_ne!(victim_remedy(true, "a"), victim_remedy(false, "a"));
    }

    /// An EMPTY fate list must not read as "everything above is yours". `all()`
    /// on an empty iterator is true, which is the vacuous-pass shape this
    /// module keeps filing, and here it would put a possessive claim under a
    /// notice listing no paths at all.
    /// AF-539: the HEADLINE must be computed from the same fates the per-path
    /// lines are. mixpeek-cicd read two notices with opposite per-path verdicts
    /// under an identical capitalised headline and concluded the guard could not
    /// tell them apart — it could, one line further down.
    #[test]
    fn the_headline_stops_saying_yours_when_every_path_is_disowned() {
        let owner = "mixpeek-cicd";

        // All committed by the owner: the possessive is TRUE, keep it.
        let mine = vec![
            PathFate::SettledByOwner("abc1234".into()),
            PathFate::SettledByOwner("def5678".into()),
        ];
        assert_eq!(
            victim_headline(&mine, owner),
            "whose edit records are YOURS"
        );

        // Every path attributed to somebody else — the exact shape of
        // mixpeek-cicd's instance 1, where the per-path line already said
        // "committed by `mvs-infra` ... not by you".
        let theirs = vec![
            PathFate::AbsorbedBy("ed4187d1".into(), "mvs-infra".into()),
            PathFate::NotTheirWork(vec!["mvs-infra".into()]),
        ];
        let h = victim_headline(&theirs, owner);
        assert!(
            !h.contains("YOURS"),
            "the headline still claims ownership over paths the body disowns: {h}"
        );
        assert!(
            h.contains("NONE"),
            "it must say so plainly, not merely soften: {h}"
        );

        // Mixed: name how many, so the reader knows the headline is not a verdict.
        let mixed = vec![
            PathFate::SettledByOwner("abc1234".into()),
            PathFate::AbsorbedBy("ed4187d1".into(), "mvs-infra".into()),
        ];
        let m = victim_headline(&mixed, owner);
        assert!(!m.contains("YOURS"), "a mixed set is not wholly yours: {m}");
        assert!(
            m.contains("1 of 2"),
            "a count beside the claim is the whole point: {m}"
        );
    }

    /// The two tests above call `victim_headline` DIRECTLY, so they stay green
    /// if the notice never calls it — measured: reverting the call site to the
    /// old constant reddened nothing. A check pinning the wrong layer is exactly
    /// as green as one pinning the right layer, so this pins the layer that
    /// actually reaches a reader: the notice's format string must INTERPOLATE
    /// the headline, not carry it.
    #[test]
    fn the_notice_interpolates_the_headline_rather_than_hardcoding_it() {
        let src = include_str!("git_guard.rs");
        let hay = src
            .split("[amux staged-guard] Session")
            .nth(1)
            .expect("the victim notice format string moved or was renamed");
        // Look only at the format string itself, up to the closing quote of the
        // template — not the whole rest of the file.
        let tmpl: String = hay.chars().take(400).collect();
        assert!(
            !tmpl.contains("whose edit records are YOURS"),
            "the headline is hardcoded in the notice again; it must come from \
             victim_headline() or it cannot disagree with the per-path lines: {tmpl}"
        );
        assert!(
            src.contains("victim_headline(&fates, &owner)"),
            "victim_headline is no longer called from the notice"
        );
    }

    /// MC-1627's REPORTED INSTANCE, encoded so the specific report cannot
    /// regress silently. mixpeek-cicd received a notice naming them on
    /// `server/tests/unit/scripts/mvs/test_mvs_write_phase_governor.py`, a file
    /// they had never opened; `git log --all` showed ONE commit, ed4187d169,
    /// trailer mvs-infra. The per-path line was already correct — it named the
    /// trailer, the sha and the peer. The HEADLINE above it said the staged set
    /// held files "whose edit records are YOURS", and that is the line they read.
    #[test]
    fn mc_1627s_reported_instance_no_longer_gets_a_possessive_headline() {
        let h = victim_headline(
            &[PathFate::AbsorbedBy("ed4187d1".into(), "mvs-infra".into())],
            "mixpeek-cicd",
        );
        assert!(
            !h.contains("YOURS"),
            "the reported instance still over-claims: {h}"
        );
        assert!(
            h.contains("NONE"),
            "one path, all disowned, must say so plainly: {h}"
        );
    }

    /// The CONTROL that keeps the above from being satisfied by never saying
    /// YOURS. An absorption BY THE OWNER is not a disownment — same variant,
    /// opposite meaning — and AtRisk/LandedOnOrigin are not disownments either.
    #[test]
    fn absorption_by_the_owner_themselves_is_not_a_disownment() {
        let owner = "mixpeek-cicd";
        let by_self = vec![PathFate::AbsorbedBy("abc1234".into(), owner.into())];
        assert_eq!(
            victim_headline(&by_self, owner),
            "whose edit records are YOURS"
        );

        let risky = vec![PathFate::AtRisk, PathFate::LandedOnOrigin("f00".into())];
        assert_eq!(
            victim_headline(&risky, owner),
            "whose edit records are YOURS"
        );

        // Empty is not a claim about anything; it must not crash or accuse.
        assert_eq!(victim_headline(&[], owner), "whose edit records are YOURS");
    }

    #[test]
    fn no_paths_is_not_a_possessive_claim() {
        let (all_settled, all_mine) = victim_flags(&[], &[]);
        assert!(all_settled, "nothing listed is nothing at risk");
        assert!(
            !all_mine,
            "nothing listed is not 'every path above is yours'"
        );
    }

    /// never learned it.
    #[tokio::test]
    async fn a_path_this_lane_never_wrote_is_not_their_work_to_lose() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);

        // The path's whole history belongs to tailspin.
        std::fs::write(dir.path().join("tick.md"), "iconik tick v1\n").unwrap();
        git(&["add", "tick.md"]);
        git(&["commit", "-q", "-m", "tick\n\nAmux-Session: tailspin"]);
        // Someone is mid-edit, so the path is genuinely dirty and NOT on origin.
        std::fs::write(dir.path().join("tick.md"), "iconik tick v1\nedit\n").unwrap();

        // PREMISE: dirty, or AtRisk is never reached and this is vacuous.
        assert!(
            git_out(&d, &["diff", "HEAD", "--name-only", "--", "tick.md"])
                .await
                .map(|o| !o.trim().is_empty())
                .unwrap_or(false),
            "fixture must be dirty"
        );

        match path_fate(&d, "tick.md", "mixpeek-general", 0, "firsthand").await {
            PathFate::NotTheirWork(writers) => {
                assert!(
                    writers.contains(&"tailspin".to_string()),
                    "name the real writers: {writers:?}"
                );
            }
            other => panic!("a lane that never wrote this path has no work to lose: {other:?}"),
        }

        // CONTROL 1 — the lane that DID write it still gets the full warning.
        // Without this the fix would have deleted the signal, not sharpened it.
        assert_eq!(
            path_fate(&d, "tick.md", "tailspin", 0, "firsthand").await,
            PathFate::AtRisk,
            "the actual author's work IS at risk and must stay loud"
        );

        // CONTROL 3 — A LANE WHOSE ONLY COMMITS ARE ON ORIGIN still counts as a
        // writer. `git log` defaults to HEAD, and on a graft-push checkout local
        // HEAD never advances, so a HEAD-only question reports the lane as a
        // non-writer of a path they landed themselves. The AMUX-3445 fixture
        // caught this before it shipped; this cell keeps it caught.
        let dir3 = tempfile::tempdir().unwrap();
        let d3 = dir3.path().to_string_lossy().to_string();
        let git3 = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d3)
                .output()
                .unwrap()
        };
        git3(&["init", "-q"]);
        git3(&["config", "user.email", "t@t"]);
        git3(&["config", "user.name", "t"]);
        std::fs::write(dir3.path().join("g.md"), "v1\n").unwrap();
        git3(&["add", "g.md"]);
        git3(&["commit", "-q", "-m", "base\n\nAmux-Session: someone-else"]);
        let base3 = String::from_utf8(git3(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        std::fs::write(dir3.path().join("g.md"), "v2\n").unwrap();
        git3(&["add", "g.md"]);
        git3(&["commit", "-q", "-m", "landed\n\nAmux-Session: grafter"]);
        git3(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git3(&["reset", "-q", "--hard", &base3]); // local HEAD back behind origin
        std::fs::write(dir3.path().join("g.md"), "v2 plus local edit\n").unwrap();
        assert_eq!(
            path_fate(&d3, "g.md", "grafter", 0, "firsthand").await,
            PathFate::AtRisk,
            "grafter's only commit is on origin, and they are still a writer here"
        );

        // CONTROL 2 — NO TRAILERS ANYWHERE is "cannot ask", not "never wrote".
        // A repo that does not use trailers must not silently suppress every
        // notice; that is the three-answers rule MC-1561 is built on.
        let dir2 = tempfile::tempdir().unwrap();
        let d2 = dir2.path().to_string_lossy().to_string();
        let git2 = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d2)
                .output()
                .unwrap()
        };
        git2(&["init", "-q"]);
        git2(&["config", "user.email", "t@t"]);
        git2(&["config", "user.name", "t"]);
        std::fs::write(dir2.path().join("plain.md"), "v1\n").unwrap();
        git2(&["add", "plain.md"]);
        git2(&["commit", "-q", "-m", "no trailer here"]);
        std::fs::write(dir2.path().join("plain.md"), "v1\nedit\n").unwrap();
        assert_eq!(
            path_fate(&d2, "plain.md", "anyone", 0, "firsthand").await,
            PathFate::AtRisk,
            "untrailered history means the question could not be asked, so stay loud"
        );
    }

    /// AF-421, rebuilt from the mirror checkout's real state (mixpeek-general,
    /// 2026-09-02).
    ///
    /// A graft-push lane ships by pushing a dangling commit built from origin
    /// bytes, so its local HEAD never advances. Every untouched file therefore
    /// reads dirty-vs-HEAD forever, which is what AMUX-3445's `LandedOnOrigin`
    /// rescue exists to forgive. But that rescue also required the INDEX to
    /// match origin — and for a path the lane has not staged, the index mirrors
    /// local HEAD, which is exactly the ref that never advances. So the rescue
    /// was unsatisfiable on the checkout class it was written for.
    ///
    /// Measured there: 276 paths dirty vs HEAD, 181 byte-identical to
    /// origin/main, 5 reaching LandedOnOrigin, 176 landed-and-unstaged reported
    /// as "your WORK is at risk".
    #[tokio::test]
    async fn a_landed_unstaged_path_is_a_receipt_even_when_the_index_trails_head() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);

        // Local HEAD holds the OLD bytes and stays there — the graft-push shape.
        std::fs::write(dir.path().join("doc.md"), "old\n").unwrap();
        git(&["add", "doc.md"]);
        git(&["commit", "-q", "-m", "old"]);
        // origin/main carries the LANDED bytes, ahead of local HEAD.
        std::fs::write(dir.path().join("doc.md"), "landed\n").unwrap();
        git(&["add", "doc.md"]);
        git(&["commit", "-q", "-m", "landed"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["reset", "-q", "--hard", "HEAD~1"]); // local HEAD back to `old`
                                                   // The worktree carries origin's bytes; the index is NOT touched, so it
                                                   // mirrors local HEAD. This is the untouched-file state, not a staged one.
        std::fs::write(dir.path().join("doc.md"), "landed\n").unwrap();

        // PREMISES, asserted so the arms below cannot be vacuously green.
        assert!(
            git_out(&d, &["diff", "HEAD", "--name-only", "--", "doc.md"])
                .await
                .map(|o| !o.trim().is_empty())
                .unwrap_or(false),
            "fixture must be dirty vs local HEAD, or AtRisk is never reached"
        );
        assert!(
            git_out(&d, &["diff", "--quiet", "origin/main", "--", "doc.md"])
                .await
                .is_some(),
            "fixture worktree must equal origin/main"
        );
        assert!(
            git_out(
                &d,
                &["diff", "--quiet", "--cached", "origin/main", "--", "doc.md"]
            )
            .await
            .is_none(),
            "fixture INDEX must differ from origin — that is the whole defect"
        );

        match path_fate(&d, "doc.md", "peer", 0, "firsthand").await {
            PathFate::LandedOnOrigin(sha) => {
                assert!(!sha.is_empty(), "receipt carries origin's sha")
            }
            other => panic!("landed and unstaged is a receipt, not an alarm: {other:?}"),
        }

        // CONTROL, and the one that keeps the loud direction default: STAGE a
        // blob that differs from origin. Now the path IS in the pending commit
        // and would revert the landed bytes, which is backend's amendment
        // specimen. It must stay AtRisk.
        std::fs::write(dir.path().join("doc.md"), "pre-graft copy\n").unwrap();
        git(&["add", "doc.md"]);
        std::fs::write(dir.path().join("doc.md"), "landed\n").unwrap();
        assert_eq!(
            path_fate(&d, "doc.md", "peer", 0, "firsthand").await,
            PathFate::AtRisk,
            "a STAGED blob differing from origin is the revert-in-waiting and stays loud"
        );

        // CONTROL 2: worktree differing from origin is still the genuine
        // at-risk case, staged or not.
        git(&["reset", "-q"]);
        std::fs::write(dir.path().join("doc.md"), "novel local work\n").unwrap();
        assert_eq!(
            path_fate(&d, "doc.md", "peer", 0, "firsthand").await,
            PathFate::AtRisk
        );
    }

    /// AMUX-3677, rebuilt from the notice's own text and the repo state that
    /// produced it.
    ///
    /// A peer commits a path; their write refreshes the victim's INFERRED
    /// (Bash+mtime) record past the victim's own commit, so
    /// `owner_committed_since` misses. The path is dirty, so `LandedOnOrigin`
    /// is consulted — and on a lane with unpushed commits it can never match.
    /// Result: "the WORK ITSELF is at risk" about work in local HEAD.
    ///
    /// The fixture deliberately has NO `origin/main` at all, which is the
    /// strongest form of "ahead of origin" and makes the old rescue path
    /// provably unavailable rather than merely unlikely.
    #[tokio::test]
    async fn an_inferred_record_over_the_owners_own_newest_commit_is_settled_not_at_risk() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);

        // alice commits the file — this is the work the notice claims is at risk.
        std::fs::write(dir.path().join("shared.rs"), "alice's work\n").unwrap();
        git(&["add", "shared.rs"]);
        git(&[
            "commit",
            "-q",
            "-m",
            "alice's change\n\nAmux-Session: alice",
        ]);

        // bob is mid-commit: the path is dirty against HEAD right now.
        std::fs::write(dir.path().join("shared.rs"), "alice's work\nbob's line\n").unwrap();

        // PREMISE, asserted so neither arm below is vacuously green: the path
        // IS dirty, and alice's commit IS the newest on it.
        assert!(
            git_out(&d, &["diff", "HEAD", "--name-only", "--", "shared.rs"])
                .await
                .map(|o| !o.trim().is_empty())
                .unwrap_or(false),
            "fixture must be dirty, or AtRisk is never reached"
        );
        assert!(owner_owns_newest_commit(&d, "shared.rs", "alice")
            .await
            .is_some());

        // TREATMENT: alice's record is INFERRED — an mtime that moved when bob
        // wrote. edit_age 0 makes `owner_committed_since` certainly miss, which
        // is what the peer's refresh does in the real case.
        match path_fate(&d, "shared.rs", "alice", 0, "inferred").await {
            PathFate::SettledByOwner(sha) => assert!(!sha.is_empty()),
            other => {
                panic!("inferred record over alice's own newest commit must be settled: {other:?}")
            }
        }

        // CONTROL 1, AND THE ONE THAT MATTERS. A FIRSTHAND record is a real
        // recorded edit of alice's that is NOT in her commit — genuinely at
        // risk. Trading a false alarm for a missed one is the only way this
        // change can do harm, so it is asserted rather than reasoned about.
        assert!(
            matches!(
                path_fate(&d, "shared.rs", "alice", 0, "firsthand").await,
                PathFate::AtRisk
            ),
            "a recorded edit newer than the owner's commit must STILL be at risk"
        );

        // CONTROL 2: if the newest commit is a PEER's, alice's bytes may have
        // been changed by it and only she can judge — no receipt.
        git(&["add", "shared.rs"]);
        git(&["commit", "-q", "-m", "bob's change\n\nAmux-Session: bob"]);
        std::fs::write(
            dir.path().join("shared.rs"),
            "alice's work\nbob's line\nmore\n",
        )
        .unwrap();
        assert!(
            owner_owns_newest_commit(&d, "shared.rs", "alice")
                .await
                .is_none(),
            "alice no longer owns the newest commit"
        );

        // CONTROL 3: an UNTRAILERED commit is nobody's. Reading a missing
        // trailer as a match would hand out receipts on any commit at all.
        std::fs::write(dir.path().join("other.rs"), "x\n").unwrap();
        git(&["add", "other.rs"]);
        git(&["commit", "-q", "-m", "no trailer here"]);
        assert!(owner_owns_newest_commit(&d, "other.rs", "alice")
            .await
            .is_none());
        assert!(owner_owns_newest_commit(&d, "other.rs", "").await.is_none());
    }

    /// AF-439. Pins the DIRECTION assertion itself, which is a narrower claim
    /// than it looks and the difference matters.
    ///
    /// `scripts/mutate.sh seams` found that swapping `dir` and `path` at
    /// commit_nudge.rs:1447 compiles and passes the entire suite. The assertion
    /// added to this function makes that swap LOUD instead of silent — a
    /// panicking debug build rather than a None the caller reads as "the owner
    /// has not committed", which reports settled work as unsettled.
    ///
    /// IT DOES NOT CLOSE THE SEAM, and this cell exists partly to say so. No
    /// test reaches that call site (the sweep needs a live lane, a repo and the
    /// guard API), so the assertion never executes there and `seams` still
    /// reports SURVIVED for it — correctly. What is pinned here is that the
    /// assertion exists and fires; what is still unheld is the argument order
    /// at a caller no test exercises.
    #[tokio::test]
    #[should_panic(expected = "must be a directory")]
    async fn owner_committed_since_rejects_a_swapped_dir_and_path() {
        let f = std::env::temp_dir().join(format!("af439-{}.txt", std::process::id()));
        std::fs::write(&f, b"x").unwrap();
        // The swapped call: a FILE where the directory belongs. Without the
        // assertion this returns None and every caller reads it as a fact
        // about the repo.
        let _ = owner_committed_since(f.to_str().unwrap(), "some/path.rs", "amux", 60).await;
    }

    /// The control. A real directory must NOT trip the assertion, or the guard
    /// above would be a function that always panics and the cell would pass for
    /// the wrong reason.
    #[tokio::test]
    async fn owner_committed_since_accepts_a_real_directory() {
        let d = std::env::temp_dir();
        // No repo there, so the git call fails and this returns None. That is
        // the point: it returns rather than panicking.
        let r = owner_committed_since(d.to_str().unwrap(), "some/path.rs", "amux", 60).await;
        assert!(r.is_none(), "a non-repo directory yields None, not a panic");
    }

    #[tokio::test]
    async fn owner_committed_since_distinguishes_committed_from_still_staged() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d)
                // A worker's own commit identity would win over the config below.
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("GIT_COMMITTER_NAME")
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "Shared Name"]);

        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "mine\n\nAmux-Session: alice"]);
        std::fs::write(dir.path().join("b.txt"), "one\n").unwrap();
        git(&["add", "b.txt"]);
        git(&["commit", "-q", "-m", "theirs\n\nAmux-Session: bob"]);

        // alice edited a.txt 3600s ago and HAS committed since -> settled.
        assert!(
            owner_committed_since(&d, "a.txt", "alice", 3600)
                .await
                .is_some(),
            "alice committed a.txt after her edit; the notice must say nothing is at risk"
        );
        // bob has no commit touching a.txt at all -> unsettled, must NOT reassure.
        assert!(
            owner_committed_since(&d, "a.txt", "bob", 3600)
                .await
                .is_none(),
            "bob never committed a.txt — reassuring him would be the dangerous direction"
        );
        // alice's commit is OLDER than a 0-second-old edit: she edited again
        // just now and has not committed it. Must not reassure.
        assert!(
            owner_committed_since(&d, "a.txt", "alice", 0)
                .await
                .is_none(),
            "an edit newer than the last commit is exactly the at-risk case"
        );
        // %an is identical for both lanes, so a name-based check would pass all
        // three above; the trailer is what makes this discriminate.
        let log = String::from_utf8(git(&["log", "--format=%an"]).stdout).unwrap();
        assert!(
            log.lines().all(|l| l == "Shared Name"),
            "fixture must share %an: {log:?}"
        );
    }

    use super::*;

    fn pair(rel: &str) -> (String, String) {
        (rel.to_string(), format!("/repo/{rel}"))
    }

    #[test]
    fn concurrent_reader_observations_cannot_claim_the_ops_research_files() {
        // Incident: a lane running repo-wide Bash reads was named owner of
        // another lane's three research files solely from moving mtimes.
        for rel in [
            "research/ops-success-plan-20260907.md",
            "research/ops-success-matrix-20260907.json",
            "research/ops-success-results-20260907.md",
        ] {
            let observations = [(
                "reader-lane".to_string(),
                HashMap::from([(format!("/repo/{rel}"), 1500.0)]),
            )];
            let mut inputs = GuardInputs::default();
            apply_observed(&mut inputs, &HashMap::new(), &observations, &[]);
            let verdict = classify(&[pair(rel)], 2000.0, 3600.0, &inputs);
            assert!(
                verdict.foreign.is_empty(),
                "a concurrent observer is not a foreign owner: {:?}",
                verdict.foreign
            );
            assert!(
                verdict
                    .shared
                    .iter()
                    .all(|row| row["owner"] != "reader-lane"),
                "a concurrent observer is not a co-author: {:?}",
                verdict.shared
            );

            // The same later observation must not erase a real writer's
            // recorded edit or turn their protected work into unclaimed work.
            let mut authored = peer_wrote(rel, "writer-lane", 1000.0);
            apply_observed(&mut authored, &HashMap::new(), &observations, &[]);
            let protected = classify(&[pair(rel)], 2000.0, 3600.0, &authored);
            assert_eq!(protected.foreign.len(), 1);
            assert_eq!(protected.foreign[0]["owner"], "writer-lane");
            assert_eq!(protected.foreign[0]["provenance"], "firsthand");
        }
    }

    fn peer_wrote(path: &str, owner: &str, ts: f64) -> GuardInputs {
        let mut g = GuardInputs::default();
        g.theirs.insert(format!("/repo/{path}"), (owner.into(), ts));
        g.theirs_firsthand.insert(format!("/repo/{path}"));
        // Set actual content evidence too, so split-risk controls exercise
        // recorded authorship rather than an inferred command record.
        g.theirs_transcript.insert(format!("/repo/{path}"));
        g
    }

    /// A path-specific inferred command record, with no recorded edit content.
    /// Bare cwd observations no longer enter this ownership map (MOS-33).
    fn peer_inferred(path: &str, owner: &str, ts: f64) -> GuardInputs {
        let mut g = GuardInputs::default();
        g.theirs.insert(format!("/repo/{path}"), (owner.into(), ts));
        g
    }

    /// AF-190, rebuilt from the incident's own artifact rather than a
    /// convenient shape.
    ///
    /// `53ae4b8b` was the tip of origin/main and did not compile. Staging
    /// `api/board.rs` took ~16 lines of `amux`'s in-flight AMUX-3607 wiring from
    /// the same file, including a call to `effective_gate_trail` whose
    /// definition lived in `db/board_store.rs` and was still uncommitted in
    /// their tree. `cargo check` and the pre-commit gate both passed, correctly:
    /// they build the TREE, which had the peer's definition, and nothing builds
    /// the COMMIT.
    ///
    /// THE CONTROL IS HALF THE TEST. A warning that fires on every commit is one
    /// nobody reads, and that is not hypothetical here: the guard already
    /// printed a discriminating insertion count for this specimen and its author
    /// read past it. So `split_risk` must be SILENT when the peer has nothing
    /// dirty outside the commit, and silent when the dirty file is theirs but
    /// already staged (including it is the fix, so warning about it would be
    /// telling someone off for doing the right thing).
    #[test]
    fn a_commit_that_splits_a_peers_work_names_what_it_leaves_behind() {
        let mut g = peer_wrote("crates/amux-server/src/api/board.rs", "amux", 100.0);
        // The peer's other half: same lane, dirty, NOT staged.
        g.theirs.insert(
            "/repo/crates/amux-server/src/db/board_store.rs".into(),
            ("amux".into(), 100.0),
        );
        g.dirty
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        g.mine_firsthand
            .insert("/repo/crates/amux-server/src/api/board.rs".into());

        let staged = [pair("crates/amux-server/src/api/board.rs")];
        let v = classify(&staged, 200.0, 3600.0, &g);
        assert_eq!(v.split_risk.len(), 1, "{:?}", v.split_risk);
        let r = &v.split_risk[0];
        assert_eq!(r["owner"], "amux");
        assert!(
            r["left_dirty"].as_array().unwrap()[0]
                .as_str()
                .unwrap()
                .ends_with("db/board_store.rs"),
            "it must NAME the file being left behind, not merely say one exists: {r}"
        );
        let why = r["why"].as_str().unwrap();
        assert!(
            why.contains("NOT in this commit"),
            "the hazard is about the COMMIT, so say so: {why}"
        );
        assert!(
            why.contains("fail to build"),
            "state the consequence — this is the check that catches an unbuildable commit \
             from a compiling tree: {why}"
        );
        assert!(
            !why.contains('?'),
            "STATE A FACT, never ask the committer a question. The guard already asked one \
             for this exact specimen (\"if that is MORE than you wrote...\") and its author \
             read past it, because the number matched what they expected: {why}"
        );

        // CONTROL 1: the peer has nothing dirty outside the commit.
        let mut quiet = peer_wrote("crates/amux-server/src/api/board.rs", "amux", 100.0);
        quiet
            .mine_firsthand
            .insert("/repo/crates/amux-server/src/api/board.rs".into());
        assert!(
            classify(&staged, 200.0, 3600.0, &quiet)
                .split_risk
                .is_empty(),
            "a co-edited staged file alone is not a split — every commit on this checkout \
             would warn, and a warning that always fires is one nobody reads"
        );

        // CONTROL 2: their other file is dirty AND staged. Including it is the
        // remedy, so warning about it would punish the correct behaviour.
        let both = [
            pair("crates/amux-server/src/api/board.rs"),
            pair("crates/amux-server/src/db/board_store.rs"),
        ];
        assert!(
            classify(&both, 200.0, 3600.0, &g).split_risk.is_empty(),
            "their two halves are BOTH in the commit, which is exactly the fix"
        );

        // CONTROL 3: a DIFFERENT peer's dirty file. The hazard is a symbol split
        // across one lane's work; unrelated dirt from a third lane is noise, and
        // attributing it here would make the message wrong as well as loud.
        let mut other = peer_wrote("crates/amux-server/src/api/board.rs", "amux", 100.0);
        other
            .mine_firsthand
            .insert("/repo/crates/amux-server/src/api/board.rs".into());
        other
            .theirs
            .insert("/repo/unrelated.rs".into(), ("desktop".into(), 100.0));
        other.dirty.insert("/repo/unrelated.rs".into());
        assert!(
            classify(&staged, 200.0, 3600.0, &other)
                .split_risk
                .is_empty(),
            "only the co-editor's OWN dirty files can split their own symbol"
        );
    }

    /// AF-414, from the specimen this warning produced about ME.
    ///
    /// Committing a frustrations.md entry, split_risk announced "amux's work is
    /// being cut in half" and named two files as "THEIR files". Both were mine:
    /// 368 insertions, 0 deletions, written minutes earlier. The prescribed
    /// remedy, "confirm with them", would have sent me to a peer about my own
    /// code. The claim used to come from a bare mtime. MOS-33 removes that
    /// source; path-specific inferred commands still need the content caveat.
    #[test]
    fn an_inferred_record_names_the_files_without_claiming_they_are_the_peers() {
        // Inferred command records on both sides, no authored content.
        let mut g = peer_inferred("crates/amux-server/src/api/board.rs", "amux", 100.0);
        g.theirs.insert(
            "/repo/crates/amux-server/src/db/board_store.rs".into(),
            ("amux".into(), 100.0),
        );
        g.theirs_firsthand
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        g.dirty
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        g.mine_firsthand
            .insert("/repo/crates/amux-server/src/api/board.rs".into());

        let staged = [pair("crates/amux-server/src/api/board.rs")];
        let v = classify(&staged, 200.0, 3600.0, &g);

        // DOWNGRADE, NEVER SUPPRESS: the build hazard is real whoever owns the
        // bytes, so the row must still be here and still name the file.
        assert_eq!(
            v.split_risk.len(),
            1,
            "the BUILD warning must survive: {:?}",
            v.split_risk
        );
        let r = &v.split_risk[0];
        assert_eq!(r["authored"], json!(false), "{r}");
        assert!(
            r["left_dirty"].as_array().unwrap()[0]
                .as_str()
                .unwrap()
                .ends_with("db/board_store.rs"),
            "still names the file left behind: {r}"
        );
        let why = r["why"].as_str().unwrap();
        assert!(
            why.contains("fail to build"),
            "the hazard still stated: {why}"
        );
        // ...and the possessive is gone, with the remedy that sends you to a peer.
        assert!(
            !why.contains("THEIR files"),
            "no ownership assertion from an mtime: {why}"
        );
        assert!(
            !why.contains("confirm with them"),
            "do not send them to a peer: {why}"
        );
        assert!(
            why.contains("mtime"),
            "say what the record actually is: {why}"
        );
        assert!(
            !why.contains('?'),
            "STATE A FACT, never ask the committer a question (the rule the authored arm keeps): {why}"
        );

        // CONTROL, and the half that keeps this honest: with TRANSCRIPT evidence
        // on both sides the claim is supportable and the full wording returns.
        // Without this cell, deleting the possessive unconditionally would pass.
        let mut a = peer_wrote("crates/amux-server/src/api/board.rs", "amux", 100.0);
        a.theirs.insert(
            "/repo/crates/amux-server/src/db/board_store.rs".into(),
            ("amux".into(), 100.0),
        );
        a.theirs_firsthand
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        a.theirs_transcript
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        a.dirty
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        a.mine_firsthand
            .insert("/repo/crates/amux-server/src/api/board.rs".into());
        let v2 = classify(&staged, 200.0, 3600.0, &a);
        assert_eq!(v2.split_risk[0]["authored"], json!(true));
        assert!(v2.split_risk[0]["why"]
            .as_str()
            .unwrap()
            .contains("THEIR files"));

        // CONTROL 2: transcript on ONE side only is not a split of their work.
        // The hazard is a symbol split ACROSS the two halves, so one authored
        // side plus one mtime side must stay downgraded.
        let mut half = peer_wrote("crates/amux-server/src/api/board.rs", "amux", 100.0);
        half.theirs.insert(
            "/repo/crates/amux-server/src/db/board_store.rs".into(),
            ("amux".into(), 100.0),
        );
        half.theirs_firsthand
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        half.dirty
            .insert("/repo/crates/amux-server/src/db/board_store.rs".into());
        half.mine_firsthand
            .insert("/repo/crates/amux-server/src/api/board.rs".into());
        assert_eq!(
            classify(&staged, 200.0, 3600.0, &half).split_risk[0]["authored"],
            json!(false),
            "authored needs BOTH sides; one is not a split of their work"
        );
    }

    /// AF-550. `cp SRC DST` writes, so `is_pure_read_command` correctly says
    /// no — but SRC is opened read-only and the mtime gate cannot tell a peer's
    /// concurrent write to SRC from ours. The lane that copies a peer's file
    /// OUT to verify it then gets an edit record for it, and the peer is warned
    /// that "the WORK ITSELF is at risk" from their own reviewer.
    /// AF-550's WIRING, which the helper test above does not cover.
    ///
    /// Found while trying to validate the frustrations entry: mutating the call
    /// site (`if source_only.contains(cand)` -> `if false`) left all 73
    /// git_guard tests green. Unwiring the carve-out entirely from the claim
    /// loop changed no test, so the entry could not be validated on a suite that
    /// could not fail for the thing it was about.
    ///
    /// This drives the decision the loop actually makes. The mtime gate after it
    /// is deliberately out of scope: naming a path is not writing it, and that
    /// separation is what keeps this honest.
    #[test]
    fn the_claim_loop_skips_copy_sources_and_pure_reads_not_just_the_helper() {
        let src = "crates/amux-server/src/api/session_verbs.rs";
        let dst = "/tmp/scratch/session_verbs.rs";

        // THE AF-550 SPECIMEN: verifying a peer's work by copying it OUT must
        // not attribute their file to the reader.
        let got = claimable_path_candidates(&format!("cp {src} {dst}"));
        assert!(
            !got.iter().any(|p| p == src),
            "the copy SOURCE must not be claimable: {got:?}"
        );
        assert!(
            got.iter().any(|p| p == dst),
            "the copy DESTINATION must still be claimable: {got:?}"
        );

        // A pure read claims nothing at all, even though it names a path.
        assert!(
            claimable_path_candidates(&format!("grep -n foo {src}")).is_empty(),
            "a pure-read command claims nothing"
        );

        // AND THE CONTROL: an ordinary write still claims. Without this, a
        // version that returned an empty Vec for everything would pass both
        // assertions above and disable attribution entirely.
        let wrote = claimable_path_candidates(&format!("echo x >> {src}"));
        assert!(
            wrote.iter().any(|p| p == src),
            "an ordinary write must still be claimable: {wrote:?}"
        );
    }

    #[test]
    fn a_copy_source_is_read_not_written_but_a_copy_destination_is_claimed() {
        let src = "crates/amux-server/src/api/session_verbs.rs";
        let dst = "/tmp/scratch/session_verbs.rs";
        let only = source_only_paths(&format!("cp {src} {dst}"));
        assert!(only.contains(src), "the source is read-only: {only:?}");
        assert!(!only.contains(dst), "the destination IS written: {only:?}");

        // Flags are not operands, and the LAST path is the destination however
        // many sources precede it.
        let many = source_only_paths("cp -r a.rs b.rs dest.rs");
        assert!(many.contains("a.rs") && many.contains("b.rs"), "{many:?}");
        assert!(!many.contains("dest.rs"), "{many:?}");

        // A path that is a destination ANYWHERE stays claimable, or a
        // copy-then-copy chain would launder a real write into a read.
        let chain = source_only_paths("cp a.rs b.rs; cp b.rs c.rs");
        assert!(chain.contains("a.rs"), "{chain:?}");
        assert!(
            !chain.contains("b.rs"),
            "b.rs is written by the first cp: {chain:?}"
        );

        // Not a copy verb, and a lone operand with no identifiable destination:
        // claim nothing rather than guess.
        assert!(source_only_paths("rm a.rs").is_empty());
        assert!(source_only_paths("cp a.rs").is_empty());

        // And the whole point: the real command that caused this. It is not a
        // pure read (it runs cargo), so the carve-out must come from the cp
        // shape, not from the read-verb list.
        let real = "cp crates/amux-server/src/api/session_verbs.rs \
                    /tmp/wt/crates/amux-server/src/api/session_verbs.rs && cargo test";
        assert!(!is_pure_read_command(real), "it really does write");
        assert!(
            source_only_paths(real).contains("crates/amux-server/src/api/session_verbs.rs"),
            "{:?}",
            source_only_paths(real)
        );
    }

    /// MC-1627 (mixpeek-cicd): mtime attribution is a time-window heuristic, so
    /// it names whoever runs the LONGEST commands. A 15-minute pytest run
    /// observes every write any peer made during those 15 minutes and reports
    /// them all as its own observations, and until now the notice could not say
    /// so, because the window existed only in the hook and the store held a
    /// timestamp.
    ///
    /// THE WINDOW IS RENDERED WHEN KNOWN AND OMITTED WHEN NOT. Absent and zero
    /// are different facts: absent means an older hook copy sent no measurement,
    /// zero would claim an instantaneous command was measured. Rendering the
    /// first as the second is the shape this whole file keeps cataloguing.
    #[test]
    fn an_observers_window_is_rendered_when_measured_and_omitted_when_not() {
        let path = "/repo/board_store.rs".to_string();
        let mk = |windows: &[(String, HashMap<String, f64>)]| {
            let mut g = GuardInputs::default();
            g.mine.insert(path.clone(), 1000.0);
            g.mine_firsthand.insert(path.clone());
            apply_observed(
                &mut g,
                &HashMap::new(),
                &[(
                    "amux-cloud".to_string(),
                    HashMap::from([(path.clone(), 1900.0)]),
                )],
                windows,
            );
            classify(&[pair("board_store.rs")], 2000.0, 3600.0, &g)
        };

        // MEASURED: a 900s command. The observer saw the write 15 minutes into
        // its own window, so it names almost nobody.
        let v = mk(&[(
            "amux-cloud".to_string(),
            HashMap::from([(path.clone(), 900.0)]),
        )]);
        let row = &v.observations[0]["observers"][0];
        assert_eq!(row["session"], "amux-cloud");
        assert_eq!(
            row["window_s"], 900,
            "the measured window must reach the notice"
        );
        assert!(
            row["why_window"]
                .as_str()
                .unwrap_or("")
                .contains("less this names anyone"),
            "the window must arrive with what it MEANS, or a reader takes a big \
             number as strong evidence rather than weak: {row}"
        );

        // UNMEASURED: an older hook copy. The key must be ABSENT, not 0.
        let v = mk(&[]);
        let row = &v.observations[0]["observers"][0];
        assert_eq!(row["session"], "amux-cloud");
        assert!(
            row.get("window_s").is_none(),
            "an unmeasured window must be omitted, never rendered as 0: {row}"
        );
        assert!(
            row.get("why_window").is_none(),
            "and its explanation with it: {row}"
        );

        // A WINDOW FOR AN OBSERVER THAT HAS NO OBSERVATION HERE IS DISCARDED.
        // The two maps are loaded independently and only the timestamp one is
        // age-filtered, so a window can outlive its observation.
        //
        // ASSERTED ON THE MAP, NOT THE RENDER. The first draft checked the
        // rendered observers list, which cannot see this: the render only walks
        // paths that HAVE observations and looks up the window by the observing
        // session, so deleting the guard entirely left that assertion green. A
        // check pinning the wrong layer is exactly as green as one pinning the
        // right layer.
        let mut g = GuardInputs::default();
        apply_observed(
            &mut g,
            &HashMap::new(),
            &[(
                "amux-cloud".to_string(),
                HashMap::from([(path.clone(), 1900.0)]),
            )],
            &[
                (
                    "amux-cloud".to_string(),
                    HashMap::from([(path.clone(), 900.0)]),
                ),
                (
                    "some-other-lane".to_string(),
                    HashMap::from([(path.clone(), 4242.0)]),
                ),
            ],
        );
        let attached = g
            .observed_windows
            .get(&path)
            .expect("the real observer's window");
        assert_eq!(attached.get("amux-cloud"), Some(&900.0));
        assert_eq!(
            attached.get("some-other-lane"),
            None,
            "a window from a lane with no observation on this path describes \
             nothing and must not be carried: {attached:?}"
        );
    }

    #[test]
    fn an_observed_echo_of_a_transcript_edit_attributes_nothing() {
        // The incident's echo and a much later sample are equally unable to
        // identify a writer. A clock window cannot turn an observation into
        // evidence of authorship; both remain inspectable uncertainty.
        for observed_at in [1002.0, 1900.0] {
            let mut g = GuardInputs::default();
            g.mine.insert("/repo/board_store.rs".into(), 1000.0);
            g.mine_firsthand.insert("/repo/board_store.rs".into());
            apply_observed(
                &mut g,
                &HashMap::new(),
                &[(
                    "amux-cloud".to_string(),
                    HashMap::from([("/repo/board_store.rs".to_string(), observed_at)]),
                )],
                &[],
            );
            let v = classify(&[pair("board_store.rs")], 2000.0, 3600.0, &g);
            assert!(v.foreign.is_empty());
            assert!(
                v.shared.is_empty(),
                "an observer is not a co-editor: {:?}",
                v.shared
            );
            assert_eq!(v.observations.len(), 1);
            assert_eq!(v.observations[0]["observers"][0]["session"], "amux-cloud");
            assert_eq!(v.observations[0]["establishes_ownership"], false);
        }

        // The real-write control needs a recorded edit, not a later mtime.
        let mut g = peer_wrote("board_store.rs", "amux-cloud", 1900.0);
        g.mine.insert("/repo/board_store.rs".into(), 1000.0);
        g.mine_firsthand.insert("/repo/board_store.rs".into());
        let v = classify(&[pair("board_store.rs")], 2000.0, 3600.0, &g);
        assert_eq!(v.shared.len(), 1, "recorded co-editing still warns");
        assert_eq!(v.shared[0]["owner"], "amux-cloud");
        assert!(v.observations.is_empty());

        // Mirror: even a later observation by ME cannot counter a writer.
        for observed_at in [1001.0, 1900.0] {
            let mut g = peer_wrote("theirs.rs", "alice", 1000.0);
            apply_observed(
                &mut g,
                &HashMap::from([("/repo/theirs.rs".to_string(), observed_at)]),
                &[],
                &[],
            );
            let v = classify(&[pair("theirs.rs")], 2000.0, 3600.0, &g);
            assert_eq!(v.foreign.len(), 1);
            assert_eq!(v.foreign[0]["owner"], "alice");
            assert!(v.shared.is_empty());
            assert_eq!(v.observations.len(), 1);
        }

        // Both Bash windows see the same write. Keep both observations without
        // minting either a foreign owner or a peer co-author.
        let mut g = GuardInputs::default();
        apply_observed(
            &mut g,
            &HashMap::from([("/repo/both.rs".to_string(), 1500.0)]),
            &[(
                "bob".to_string(),
                HashMap::from([("/repo/both.rs".to_string(), 1501.0)]),
            )],
            &[],
        );
        let v = classify(&[pair("both.rs")], 2000.0, 3600.0, &g);
        assert!(v.foreign.is_empty());
        assert!(v.shared.is_empty());
        assert_eq!(v.observations[0]["mine_age_secs"], 500);
        assert_eq!(v.observations[0]["observers"][0]["age_secs"], 499);
    }

    /// AMUX-3662, rebuilt from the live specimen rather than a convenient shape.
    ///
    /// Probing `api/board.rs` returned `age_secs: 455, mine_age_secs: 455,
    /// owner: amux-frustrations` and no signal of any kind. Their claim was
    /// REAL (commit 8575cc6f touched that file at 12:18:08); my only contact
    /// was `sed -n '2270,2300p'`, a read. So the phantom was MINE — and
    /// `co_signal` correctly stayed silent, because it only fires when the
    /// PEER's claim is observed.
    ///
    /// Both claims rendered in the same shape, which is worse than a missing
    /// warning: the day before, the identical equal-age signature was read as
    /// "the peer is the phantom" and cost a wipe-apology sweep to an innocent
    /// peer. A symmetric instrument answering an asymmetric question gets read
    /// whichever way the reader already leans.
    #[test]
    fn observations_do_not_dilute_either_sides_recorded_write() {
        // AMUX-3662: the requester's only contact was a read of board.rs,
        // while amux-frustrations had actually written it. The observation
        // remains visible without upgrading the reader to co-author.
        let mut g = peer_wrote("board.rs", "amux-frustrations", 1000.0);
        apply_observed(
            &mut g,
            &HashMap::from([("/repo/board.rs".to_string(), 1600.0)]),
            &[],
            &[],
        );
        let v = classify(&[pair("board.rs")], 2000.0, 3600.0, &g);
        assert_eq!(v.foreign.len(), 1);
        assert_eq!(v.foreign[0]["provenance"], "firsthand");
        assert_eq!(v.observations[0]["mine_age_secs"], 400);
        assert!(v.shared.is_empty());

        // Genuine co-authorship retains both recorded ages/provenances, even
        // when both sessions later observe mtimes from unrelated commands.
        let mut g = peer_wrote("board.rs", "bob", 1500.0);
        g.mine.insert("/repo/board.rs".into(), 1000.0);
        g.mine_firsthand.insert("/repo/board.rs".into());
        apply_observed(
            &mut g,
            &HashMap::from([("/repo/board.rs".to_string(), 1700.0)]),
            &[(
                "reader".to_string(),
                HashMap::from([("/repo/board.rs".to_string(), 1900.0)]),
            )],
            &[],
        );
        let v = classify(&[pair("board.rs")], 2000.0, 3600.0, &g);
        assert_eq!(v.shared.len(), 1);
        assert_eq!(v.shared[0]["owner"], "bob");
        assert_eq!(v.shared[0]["mine_age_secs"], 1000);
        assert_eq!(v.shared[0]["age_secs"], 500);
        assert_eq!(v.shared[0]["mine_provenance"], "transcript");
        assert_eq!(v.shared[0]["their_provenance"], "transcript");
        assert_eq!(v.observations[0]["mine_age_secs"], 300);
        assert_eq!(v.observations[0]["observers"][0]["session"], "reader");
    }

    /// AF-179, rebuilt from the reported specimen's own numbers.
    ///
    /// amux committed `scripts/token-baseline.py`, a file they wrote from
    /// scratch, and the guard told them it "was also edited by session
    /// 'amux-frustrations' 6m ago". That session never opened it: a two-minute
    /// `cargo test` had walked the repo and filed an OBSERVED record for every
    /// mtime that moved inside its window, including the real author's.
    ///
    /// The hedge that exists for this (AMUX-3497) stayed silent, because it was
    /// gated on the two timestamps agreeing within RECENCY_SKEW_MARGIN_S. The
    /// author kept writing until ~20:29 and the peer's walk had sampled at
    /// 20:10, so the gap was ~1000s against a 5s margin. The longer the real
    /// author works, the further apart the clocks, so the hedge was least able
    /// to fire exactly where the wrong name is hardest to dismiss.
    ///
    /// THE CONTROL IS THE SECOND HALF AND IT IS A LOGIC CONTROL: a peer claim
    /// from a TRANSCRIPT still carries no marker, because a transcript records
    /// who wrote it and there is nothing to hedge. Widening the gate to "any
    /// observed-only peer claim" must not widen it to firsthand ones.
    #[test]
    fn a_long_authorship_sampled_by_a_peers_bash_window_is_marked_as_observed() {
        // AF-179: a long cargo test sampled another lane's ongoing authorship.
        // Both the short and incident-sized gap retain countable observations,
        // and neither gap establishes an owner.
        for mine_at in [2029.0, 3010.0] {
            let mut g = GuardInputs::default();
            apply_observed(
                &mut g,
                &HashMap::from([("/repo/token-baseline.py".to_string(), mine_at)]),
                &[(
                    "amux-frustrations".to_string(),
                    HashMap::from([("/repo/token-baseline.py".to_string(), 2010.0)]),
                )],
                &[],
            );
            let v = classify(&[pair("token-baseline.py")], 3100.0, 3600.0, &g);
            assert!(v.shared.is_empty());
            assert!(v.foreign.is_empty());
            assert_eq!(v.observations.len(), 1);
            assert_eq!(
                v.observations[0]["observers"][0]["session"],
                "amux-frustrations"
            );
            assert_eq!(v.observations[0]["observers"][0]["age_secs"], 1090);
            assert_eq!(
                v.observations[0]["mine_age_secs"],
                (3100.0 - mine_at) as i64
            );
            assert_eq!(v.observations[0]["provenance"], "observed");
            assert!(v.observations[0]["why"]
                .as_str()
                .unwrap()
                .contains("not who wrote it"));
        }

        let mut g = peer_wrote("t.rs", "alice", 1000.0);
        g.mine.insert("/repo/t.rs".into(), 3000.0);
        g.mine_firsthand.insert("/repo/t.rs".into());
        let v = classify(&[pair("t.rs")], 4000.0, 3600.0, &g);
        assert_eq!(v.shared.len(), 1);
        assert_eq!(v.shared[0]["owner"], "alice");
        assert!(
            v.observations.is_empty(),
            "recorded writes need no observation caveat"
        );
    }

    /// A CURRENT hook was told hourly that it was outdated, and the remedy
    /// could not fix it (log sweep, 2026-08-24).
    ///
    /// `git-shared-guard.py` is a Claude Code PreToolUse hook, not a git hook,
    /// and it POSTs `{session, dir, paths, op: "discard"}` here with no
    /// `guard_version`. Keying "outdated" on that field alone made every lane
    /// running GUARD_VERSION 6 look pre-rust: 9 distinct (lane, checkout) pairs
    /// warned per hour, including this checkout, whose hook was byte-identical
    /// to the tracked source.
    ///
    /// THE SPECIMEN IS THE SECOND CELL. The first is the control: a genuinely
    /// pre-rust hook sends neither field and must STILL warn, or the fix has not
    /// narrowed the warning, it has deleted it.
    #[test]
    fn a_modern_client_without_guard_version_is_not_an_outdated_git_hook() {
        // CONTROL — neither field: a real pre-rust hook. Must still warn.
        assert!(
            hook_is_outdated(0, false),
            "a hook sending neither op nor guard_version is the case this warning exists for"
        );
        // THE SPECIMEN — git-shared-guard.py: op present, no guard_version.
        assert!(
            !hook_is_outdated(0, true),
            "a client that sends `op` is modern; accusing it names the wrong component and \
             prescribes a reinstall that cannot change anything"
        );
        // A current git hook: both fields.
        assert!(!hook_is_outdated(6, true));
        // And version alone is still sufficient, so a future client that sends a
        // version but no op is not swept back in.
        assert!(!hook_is_outdated(2, false));
    }

    /// AMUX-3128 FIRING PATH: a read-only command must not mint an inferred edit,
    /// so a lane inspecting a peer's file is never flagged as its co-author. The
    /// reported specimen (`ls -t digests/`, `head -40 digests/<f>`) leads this list.
    #[test]
    fn read_only_commands_attribute_nothing() {
        for cmd in [
            "ls -t digests/",
            "head -40 digests/2026-08-15.md",
            "cat crates/foo.rs",
            "grep -n needle src/lib.rs",
            "tail -20 logs/server.log",
            "wc -l a.py",
            "stat file.json",
            "diff a.txt b.txt",
            "find . -name x.rs",
            "head foo.md | grep x",
            "cat a.md | head -5 | wc -l",
            // AMUX-2841's first observed specimens, both from one session on
            // 2026-09-04, both verbatim. A loop and a command substitution over
            // nothing but reads; before this they classified as potential writes
            // and minted a self-claim on frustrations.md while a PEER was
            // committing it.
            "for c in AF-485 AF-481; do printf '  %s: ' $c; \
             git show HEAD:frustrations.md | grep -c \"CARD: $c\"; done",
            "echo \"count: $(git show HEAD:frustrations.md | grep -c '^## ')\"",
            "if [ -f a.md ]; then cat a.md; fi",
            "while read -r l; do echo \"$l\"; done",
            // AMUX-2841's THIRD specimen, 2026-09-04, verbatim. A stream sed has
            // no file operand: it reads stdin and writes stdout and cannot touch
            // a file. Requiring `-n` here claimed board_drive.rs off a peer's
            // concurrent commit.
            "git show HEAD:crates/x.rs | grep -c 'oldest-first' | sed 's/^/  n: /'",
            "cat a.md | sed 's/foo/bar/'",
            "grep x a.md | sed -e 's/a/b/' -e 's/c/d/'",
        ] {
            assert!(is_pure_read_command(cmd), "should be pure read: {cmd}");
        }
    }

    /// A STREAM SED IS A READ; A SED WITH A FILE OPERAND KEEPS ITS CAUTION.
    /// The `-n` requirement is correct when sed NAMES a file and wrong when it
    /// filters a pipe. These are the writes that must stay authored.
    #[test]
    fn a_sed_that_can_reach_a_file_is_still_not_a_read() {
        for cmd in [
            "sed -i s/a/b/ notes.md",
            "sed -i.bak s/a/b/ notes.md",
            "cat a | sed -ni s/a/b/ notes.md",
            "cat a | sed 's/x/y/w out.txt'",
            "sed 's/a/b/' notes.md",
            "cat a | sed --in-place s/a/b/ notes.md",
        ] {
            assert!(
                !is_pure_read_command(cmd),
                "a file-reaching sed read as pure: {cmd}"
            );
        }
    }

    /// STRUCTURE MUST NOT LAUNDER A WRITE (AMUX-2841 fix, 2026-09-04).
    ///
    /// The fix skips shell keywords and punctuation so a loop over reads is a
    /// read. The direction that must never break is the other one: a mutation
    /// inside the same structure still has to be authored, or the guard stops
    /// protecting anything. The check is conjunctive per segment, and this is
    /// what asserts that it stayed that way.
    #[test]
    fn shell_structure_does_not_launder_a_write() {
        for cmd in [
            "for f in *.rs; do rm $f; done",
            "if [ -f a.md ]; then sed -i s/a/b/ a.md; fi",
            "while read -r l; do echo $l > out.txt; done",
            "for c in 1 2; do git add frustrations.md; done",
            "echo \"$(git commit -am wip)\"",
        ] {
            assert!(
                !is_pure_read_command(cmd),
                "structure laundered a write: {cmd}"
            );
        }
    }

    /// AF-123's own-shell workflow stays committable without claiming that
    /// an observation identifies its writer (AF-746).
    #[test]
    fn own_shell_observations_work_without_weakening_recorded_or_blind_protection() {
        // AF-123's legitimate case: an own shell edit and a fully visible
        // checkout with no peer claim must remain committable.
        let mut own = GuardInputs::default();
        apply_observed(
            &mut own,
            &HashMap::from([("/repo/f.rs".to_string(), 1900.0)]),
            &[],
            &[],
        );
        let v = classify(&[pair("f.rs")], 2000.0, 3600.0, &own);
        assert!(v.foreign.is_empty());
        assert_eq!(v.unclaimed.len(), 1);
        assert_eq!(v.observations.len(), 1);
        assert!(!own.mine.contains_key("/repo/f.rs"));
        assert!(!own.mine_firsthand.contains("/repo/f.rs"));

        // A reader's mtime must never displace an actual writer, whether its
        // sample is older, tied, or much later. Recency cannot prove authorship.
        for observed_at in [100.0, 1000.0, 1900.0] {
            let mut g = peer_wrote("f.rs", "alice", 1000.0);
            apply_observed(
                &mut g,
                &HashMap::from([("/repo/f.rs".to_string(), observed_at)]),
                &[],
                &[],
            );
            let v = classify(&[pair("f.rs")], 2000.0, 3600.0, &g);
            assert_eq!(v.foreign.len(), 1, "sample={observed_at}: {:?}", v.foreign);
            assert_eq!(v.foreign[0]["owner"], "alice");
            assert_eq!(v.foreign[0]["provenance"], "firsthand");
            assert!(v.shared.is_empty());
        }

        // A reader also cannot supersede an inferred command record or change
        // its restore provenance, even when the observer is the same session.
        let mut g = GuardInputs::default();
        g.theirs.insert("/repo/g.rs".into(), ("bob".into(), 100.0));
        g.theirs_restore.insert("/repo/g.rs".into());
        apply_observed(
            &mut g,
            &HashMap::new(),
            &[(
                "bob".to_string(),
                HashMap::from([("/repo/g.rs".to_string(), 500.0)]),
            )],
            &[],
        );
        let v = classify(&[pair("g.rs")], 2000.0, 3600.0, &g);
        assert_eq!(v.foreign[0]["provenance"], "restore");
        assert_eq!(v.foreign[0]["age_secs"], 1900);
        assert_eq!(v.observations[0]["observers"][0]["age_secs"], 1500);

        // A bare observation is not grounds to release unknown staged work
        // while a cotenant is invisible. Both observer identities remain visible
        // only as observations; the old-client blocker keeps its anonymous owner.
        let mut blind = GuardInputs {
            blind_cotenant: true,
            ..Default::default()
        };
        apply_observed(
            &mut blind,
            &HashMap::from([("/repo/unknown.rs".to_string(), 1500.0)]),
            &[(
                "reader".to_string(),
                HashMap::from([("/repo/unknown.rs".to_string(), 1501.0)]),
            )],
            &[],
        );
        let v = classify(&[pair("unknown.rs")], 2000.0, 3600.0, &blind);
        assert_eq!(v.foreign.len(), 1);
        assert_eq!(v.foreign[0]["owner"], "");
        assert_eq!(v.observations.len(), 1);
    }

    /// AF-130, rebuilt from the incident's own timeline: f84a485 committed at
    /// 12:26:04, the observed record for the SAME `cat >>` minted at 12:26:38
    /// because the hook fires after the whole compound command — so the
    /// record postdated the commit and `owner_committed_since` (strictly
    /// newer wins) could never settle it. The false AtRisk notice fired on
    /// correctly-committed work, on every edit-then-commit-in-one-Bash-call,
    /// which is the dominant bypass-permissions shape. The fix is stamping
    /// the REPORTED mtime; these cells pin the parse.
    /// MC-1627: the hook's window must survive the parse, and an ABSENT one
    /// must stay absent. `None` says nobody measured; `Some(0.0)` says the
    /// command was instantaneous. Collapsing the first into the second would
    /// report a measurement that was never taken.
    #[test]
    fn a_reported_window_survives_the_parse_and_an_absent_one_stays_absent() {
        let now = 2000.0;
        let body = json!({"paths": [
            {"path": "/repo/measured.rs", "mtime": 1500.0, "window_s": 900.0},
            {"path": "/repo/unmeasured.rs", "mtime": 1500.0},
            "/repo/bare.rs",
        ]});
        let rows = parse_observed_reports(&body, now);
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0].2,
            Some(900.0),
            "a measured window must reach the store"
        );
        assert_eq!(
            rows[1].2, None,
            "an object with no window_s measured nothing"
        );
        assert_eq!(rows[2].2, None, "a bare string is an older hook copy");
        // The timestamp is untouched by any of this.
        assert_eq!(rows[0].1, 1500.0);
        assert_eq!(
            rows[2].1, now,
            "a bare string still stamps with the server clock"
        );

        // JUNK IS REJECTED, NOT DEFAULTED. A negative or non-finite window is
        // not a measurement, and passing it through would render as evidence.
        for junk in [
            json!(-1.0),
            json!("900"),
            json!(null),
            json!(f64::MAX * 2.0),
        ] {
            let b = json!({"paths": [
                {"path": "/repo/j.rs", "mtime": 1500.0, "window_s": junk},
            ]});
            assert_eq!(
                parse_observed_reports(&b, now)[0].2,
                None,
                "a window of {junk} is not a measurement"
            );
        }
    }

    #[test]
    fn observed_report_stamps_the_file_mtime_not_the_hook_time() {
        let now = 2000.0;
        // The AF-130 cell: a reported mtime in the past is KEPT. Reverting the
        // fix (stamping `now`) fails here on behavior.
        let body = serde_json::json!({"paths": [{"path": "/repo/x.rs", "mtime": 1500.0}]});
        let rows = parse_observed_reports(&body, now);
        assert_eq!(
            rows,
            vec![("/repo/x.rs".to_string(), 1500.0, None)],
            "a reported mtime must survive as the record's timestamp — hook-run \
             time postdates the commit in the one-Bash-call shape and manufactures \
             false AtRisk notices"
        );
        // Bare string (older installed hook copy): hook-time stamp, i.e. the
        // pre-AF-130 behavior — degraded toward over-warning, never silence.
        let body = serde_json::json!({"paths": ["/repo/y.rs"]});
        assert_eq!(
            parse_observed_reports(&body, now),
            vec![("/repo/y.rs".to_string(), now, None)]
        );
        // A future mtime clamps to now: a skewed clock must not mint a record
        // that outlives the pruning window.
        let body = serde_json::json!({"paths": [{"path": "/repo/z.rs", "mtime": 99999.0}]});
        assert_eq!(
            parse_observed_reports(&body, now),
            vec![("/repo/z.rs".to_string(), now, None)]
        );
        // Junk rows (no path, wrong types, empty) are skipped, not defaulted.
        let body = serde_json::json!({"paths": [{"mtime": 1.0}, 42, "", {"path": "  "}]});
        assert!(parse_observed_reports(&body, now).is_empty());
    }

    /// AC-355's gate bit, both directions (mutation-sweep survivor #1: forcing
    /// the derivation constant passed the whole suite either way, and the
    /// `false` direction re-opens the exact bug — unclaimed paths never block).
    #[test]
    fn a_live_blind_cotenant_gates_unclaimed_paths() {
        assert!(
            gates_unclaimed(&["blind-lane".into()]),
            "a live blind cotenant must force unclaimed paths to block — UNKNOWN as SAFE is AC-355"
        );
        assert!(!gates_unclaimed(&[]),
                "no blind cotenant, no gate — forcing this true would block every unclaimed path everywhere");
    }

    /// The observed-edits STORE half (mutation-sweep survivors #2-4): the parse
    /// half got pinned because it got reviewed, and the retention/cap/ordering
    /// semantics next to it had nothing — deleting the window prune, reversing
    /// the cap sort, or removing the cap entirely each passed all 1171 tests.
    /// All three through the real handler against a real store.
    /// MC-1627: the window map is stored beside the timestamp map, so the two
    /// can drift. This pins the three ways they must not.
    #[tokio::test]
    async fn a_stored_window_tracks_its_timestamp_and_never_outlives_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("w.db")).unwrap());
        let post = |body: Value| {
            let st = crate::api::AppState {
                store: store.clone(),
                started: std::time::Instant::now(),
                build_hash: "test".into(),
                auth_token: None,
                reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            };
            let mut h = HeaderMap::new();
            h.insert("x-amux-session", "win-pin".parse().unwrap());
            async move { observed_edits(axum::extract::State(st), h, axum::Json(body)).await }
        };
        let read = |key: &str| -> HashMap<String, f64> {
            store
                .read()
                .unwrap()
                .query_row("SELECT value FROM prefs WHERE key=?1", [key], |r| {
                    r.get::<_, String>(0)
                })
                .ok()
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default()
        };
        let now = now_epoch();

        // 1. A measured window is persisted next to its path.
        let _ = post(json!({"paths": [
            {"path": "/tmp/a.txt", "mtime": now - 5.0, "window_s": 900.0},
        ]}))
        .await;
        // KEY-AGNOSTIC: the store realpaths the reported path, and on this
        // platform /tmp is a symlink to /private/tmp, so a literal key here
        // asserts the wrong thing and fails on a correct store.
        let only = |key: &str| -> Vec<f64> { read(key).into_values().collect() };
        assert_eq!(only("observed_windows:win-pin"), vec![900.0]);

        // 2. A NEWER report from an older hook copy (no window) must REMOVE the
        // stale one, not leave it attached to a timestamp it never described.
        // Without this the window silently becomes a claim about a different
        // observation than the one it was measured for.
        let _ = post(json!({"paths": [
            {"path": "/tmp/a.txt", "mtime": now - 1.0},
        ]}))
        .await;
        assert!(
            only("observed_windows:win-pin").is_empty(),
            "a window must not survive a newer observation that measured none"
        );

        // 3. An OLDER report loses the merge, so it must not install its window
        // over the winning timestamp either.
        let _ = post(json!({"paths": [
            {"path": "/tmp/a.txt", "mtime": now - 600.0, "window_s": 42.0},
        ]}))
        .await;
        assert!(
            only("observed_windows:win-pin").is_empty(),
            "only the observation that WINS the merge records its window"
        );

        // 4. The window map may only describe paths the timestamp map holds.
        let ts = read("observed_edits:win-pin");
        for path in read("observed_windows:win-pin").keys() {
            assert!(
                ts.contains_key(path),
                "{path} has a window but no timestamp, so it describes nothing"
            );
        }
    }

    #[tokio::test]
    async fn observed_store_prunes_the_window_and_the_cap_drops_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let mk_state = || crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let hdrs = || {
            let mut h = HeaderMap::new();
            h.insert("x-amux-session", "obs-pin".parse().unwrap());
            h
        };
        let post = |body: Value| {
            let st = mk_state();
            let h = hdrs();
            async move { observed_edits(axum::extract::State(st), h, axum::Json(body)).await }
        };
        let read_map = || -> HashMap<String, f64> {
            store
                .read()
                .unwrap()
                .query_row(
                    "SELECT value FROM prefs WHERE key='observed_edits:obs-pin'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default()
        };
        let now = now_epoch();
        // Window prune (L726): a record far beyond OBSERVED_WINDOW_S is
        // dropped from the PRIOR map on the next write. Without the retain it
        // lives forever and a stale observation vetoes AF-27 indefinitely.
        let _ = post(json!({"paths": [{"path": "/repo-obs/ancient.rs", "mtime": now - 30_000.0}]}))
            .await;
        let _ = post(json!({"paths": [{"path": "/repo-obs/fresh.rs", "mtime": now}]})).await;
        let m = read_map();
        assert!(m.contains_key("/repo-obs/fresh.rs"));
        assert!(
            !m.contains_key("/repo-obs/ancient.rs"),
            "a record older than the window must be pruned at the next write, not live forever"
        );
        // Cap (L764) + sort direction (L762): 1 fresh + 500 batch = 501 rows,
        // one over the cap. The cap must hold at exactly OBSERVED_MAX_ROWS and
        // the victim must be the OLDEST — "the newest observation is the one
        // the next commit is about".
        let batch: Vec<Value> = (0..OBSERVED_MAX_ROWS)
            .map(|i| json!({"path": format!("/repo-obs/p{i:03}.rs"), "mtime": now - 600.0 + i as f64}))
            .collect();
        let _ = post(json!({"paths": batch})).await;
        let m = read_map();
        assert_eq!(m.len(), OBSERVED_MAX_ROWS, "the row cap must actually cap");
        assert!(
            m.contains_key("/repo-obs/fresh.rs"),
            "the NEWEST record must survive the cap — a reversed sort drops it first"
        );
        assert!(
            !m.contains_key("/repo-obs/p000.rs"),
            "the OLDEST record is the cap's victim, per the design comment"
        );
    }

    /// Restore this test-only process setting independently of HomeGuard,
    /// whose restoration is intentionally scoped to the server.env channel.
    /// Callers hold settings::test_env::LOCK (directly or through HomeGuard).
    struct StagedGuardSettingRestore(Option<std::ffi::OsString>);

    impl StagedGuardSettingRestore {
        fn enable() -> Self {
            let prior = Self(std::env::var_os("AMUX_STAGED_GUARD"));
            std::env::set_var("AMUX_STAGED_GUARD", "1");
            prior
        }
    }

    impl Drop for StagedGuardSettingRestore {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("AMUX_STAGED_GUARD", value),
                None => std::env::remove_var("AMUX_STAGED_GUARD"),
            }
        }
    }

    #[test]
    fn staged_guard_fixture_restores_absent_and_present_settings() {
        let _lock = crate::api::settings::test_env::LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _original = StagedGuardSettingRestore(std::env::var_os("AMUX_STAGED_GUARD"));
        for prior in [None, Some(std::ffi::OsString::from("off"))] {
            match &prior {
                Some(value) => std::env::set_var("AMUX_STAGED_GUARD", value),
                None => std::env::remove_var("AMUX_STAGED_GUARD"),
            }
            {
                let _enabled = StagedGuardSettingRestore::enable();
                assert!(guard_enabled());
            }
            assert_eq!(std::env::var_os("AMUX_STAGED_GUARD"), prior);
        }
    }

    /// MOS-33's stored-data caller control. This intentionally has no Claude
    /// transcript: the resolver's root is the real HOME, so the test uses
    /// unique, nonexistent project/session paths and never writes there.
    /// Recorded-writer protection is covered separately through the real
    /// apply_observed -> classify -> Envelope path above.
    #[tokio::test]
    async fn stored_observations_reach_the_actual_guard_without_naming_the_reader() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("amux-home");
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(repo.join("research")).unwrap();
        let repo = std::fs::canonicalize(repo).unwrap();
        let mut init_command = std::process::Command::new("git");
        init_command.args(["init", "-q"]).current_dir(&repo);
        // A hook/test runner may export GIT_DIR, GIT_WORK_TREE, GIT_INDEX_FILE,
        // or other repository-local overrides. Strip them for this mutating
        // child only, so initialization cannot escape the disposable fixture.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                init_command.env_remove(key);
            }
        }
        let init = init_command.output().unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        assert!(
            repo.join(".git").is_dir(),
            "git init must create the fixture's own repository"
        );
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let requester = format!("mos33-committer-{}-{stamp}", std::process::id());
        let reader = format!("mos33-reader-{}-{stamp}", std::process::id());
        for name in [&requester, &reader] {
            std::fs::write(
                home.join("sessions").join(format!("{name}.env")),
                format!(
                    "CC_DIR=\"{}\"\nCC_ITERM2_SESSION_ID=\"unit-test-no-runtime\"\n",
                    repo.display(),
                ),
            )
            .unwrap();
        }
        let _env = crate::api::settings::test_env::set_home(&home);
        // Declared after HomeGuard so this restores before its lock is released.
        let _guard_setting = StagedGuardSettingRestore::enable();
        assert_eq!(crate::config::amux_home(), home);
        assert!(session_jsonl_path(&requester).is_none());
        assert!(session_jsonl_path(&reader).is_none());
        let paths = [
            "research/ops-success-plan-20260907.md",
            "research/ops-success-matrix-20260907.json",
            "research/ops-success-results-20260907.md",
        ];
        for path in paths {
            std::fs::write(repo.join(path), "owned test fixture\n").unwrap();
        }
        let store = std::sync::Arc::new(crate::db::Store::open(&home.join("test.db")).unwrap());
        let state = crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "mos33-test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let headers = |name: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-amux-session", name.parse().unwrap());
            h
        };
        let request = json!({
            "dir": repo, "paths": paths, "session": requester,
            "op": "commit", "guard_version": 6,
        });
        let body = axum::body::Bytes::from(serde_json::to_vec(&request).unwrap());
        // Same handler and three-path denominator before any reports.
        let (code, before) =
            staged_guard_inner(Some(state.clone()), headers(&requester), body.clone()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(before.0["undecided"], false, "{}", before.0);
        assert_eq!(before.0["cotenants"], json!([reader]));
        assert_eq!(before.0["observations"], json!([]));
        assert_eq!(before.0["unclaimed"].as_array().unwrap().len(), paths.len());

        let now = now_epoch();
        // Compute this once, so both sides of the assertion below read one
        // value rather than two derivations of it.
        //
        // That alone was 61660487's fix and it did NOT stop the failure
        // (ATE-93, then AF-595). The comment here used to blame codegen and
        // state that "the JSON round trip preserved the value exactly", which
        // is backwards and is why the recurrence was read as a flake twice:
        // serde_json's DEFAULT float parser is not correctly rounded, so
        // `to_string` -> `from_str` moved this timestamp one ULP on 12.3% of
        // clock samples. The workspace now enables serde_json's
        // `float_roundtrip`, which is what makes the assertion below true;
        // `invariants::checks::f64_survives_json_roundtrip` fails if that
        // feature is ever dropped.
        let observed_mtime = now - 10.0;
        let reports: Vec<Value> = paths
            .iter()
            .map(|path| {
                json!({
                    "path": repo.join(path), "mtime": observed_mtime,
                })
            })
            .collect();
        let (code, posted) = observed_edits(
            axum::extract::State(state.clone()),
            headers(&reader),
            Json(json!({"paths": reports})),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(posted.0["stored"], paths.len());
        let saved: String = store
            .read()
            .unwrap()
            .query_row(
                "SELECT value FROM prefs WHERE key=?1",
                [observed_key(&reader)],
                |r| r.get(0),
            )
            .unwrap();
        let legacy_map: HashMap<String, f64> = serde_json::from_str(&saved).unwrap();
        assert_eq!(legacy_map.len(), paths.len());
        assert_eq!(
            legacy_map[&realpath(&repo.join(paths[0]))],
            observed_mtime,
            "the observation timestamp must survive its JSON/SQLite round trip exactly"
        );

        // This is the production loader, not a manually populated GuardInputs.
        let (code, after) = staged_guard_inner(Some(state), headers(&requester), body).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(after.0["undecided"], false, "{}", after.0);
        assert_eq!(after.0["foreign"], json!([]), "{}", after.0);
        assert_eq!(after.0["shared"], json!([]), "{}", after.0);
        assert_eq!(after.0["unclaimed"].as_array().unwrap().len(), paths.len());
        let rows = after.0["observations"].as_array().unwrap();
        assert_eq!(rows.len(), paths.len());
        for (row, path) in rows.iter().zip(paths) {
            assert_eq!(row["path"], path);
            assert_eq!(row["establishes_ownership"], false);
            assert_eq!(row["mine_age_secs"], Value::Null);
            assert_eq!(row["observers"].as_array().unwrap().len(), 1);
            assert_eq!(row["observers"][0]["session"], reader);
            assert!(row["observers"][0]["age_secs"].as_i64().unwrap() >= 10);
        }
        let queued: i64 = store
            .read()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM steering_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            queued, 0,
            "an observation cannot enqueue an owner notice, even in this private store"
        );
    }

    /// AF-127, the design's two load-bearing refusals plus the episode
    /// bookkeeping, exercised through the real handler:
    /// - `proceeded` without a declared override is REJECTED — inferring it
    ///   is the D1 scraper pattern and bundles the audited override with the
    ///   reflexive ack, the two cases this table exists to separate.
    /// - a peer cannot close someone else's block.
    /// - attaching an outcome closes the episode's older retry-blocks as
    ///   'superseded', so they cannot inflate the inferred-aborted cell.
    #[tokio::test]
    async fn guard_outcome_takes_declared_overrides_and_closes_the_episode() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let mk_state = || crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let now = now_epoch();
        store
            .write(move |conn| {
                // alice's retry episode (1 then 2), and bob's separate block.
                for (id, sess, d) in
                    [(1, "alice", "/repo"), (2, "alice", "/repo"), (3, "bob", "/other")]
                {
                    conn.execute(
                        "INSERT INTO guard_verdicts (id, ts, session, dir, verdict, n_foreign, guard_version) \
                         VALUES (?1, ?2, ?3, ?4, 'block', 1, 6)",
                        rusqlite::params![id, now - 100.0 + id as f64, sess, d],
                    )?;
                }
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();
        let hdrs = |sess: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-amux-session", sess.parse().unwrap());
            h
        };
        let call = |sess: &str, body: Value| {
            let st = mk_state();
            let h = hdrs(sess);
            async move { guard_outcome(axum::extract::State(st), h, axum::Json(body)).await }
        };
        // Refusal 1: proceeded without the declared override.
        let (code, _) = call(
            "alice",
            json!({"resolution": "proceeded", "basis": "declared", "verdict_id": 2}),
        )
        .await;
        assert_eq!(
            code,
            StatusCode::BAD_REQUEST,
            "proceeded must carry the declared override"
        );
        // Refusal 1b (amux-frustrations' review gap): a CLIENT may not claim
        // basis="inferred" — that label is server-assigned only, and it is
        // the property the read-time arithmetic leans on. Before this cell,
        // widening the whitelist passed the entire suite.
        let (code, _) = call(
            "alice",
            json!({"resolution": "trimmed", "basis": "inferred", "verdict_id": 2}),
        )
        .await;
        assert_eq!(
            code,
            StatusCode::BAD_REQUEST,
            "inferred is server-assigned, never client-claimed"
        );
        // Refusal 2: bob cannot close alice's row.
        let (code, body) = call(
            "bob",
            json!({"resolution": "proceeded", "basis": "declared",
                   "override": "verified_solo", "verdict_id": 2}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            body.0["attached"], false,
            "a peer must not close someone else's block"
        );
        // The real attach: alice, by id, SOLO declared.
        let (code, body) = call(
            "alice",
            json!({"resolution": "proceeded", "basis": "declared",
                   "override": "verified_solo", "verdict_id": 2, "elapsed_s": 42.0}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body.0["attached"], true);
        assert_eq!(body.0["link"], "marker");
        let row = |id: i64| -> (Option<String>, Option<String>, Option<String>) {
            store
                .read()
                .unwrap()
                .query_row(
                    "SELECT resolution, override_used, outcome_link FROM guard_verdicts WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
        };
        assert_eq!(
            row(2),
            (
                Some("proceeded".into()),
                Some("verified_solo".into()),
                Some("marker".into())
            ),
            "the declared override is the record — SOLO and ALLOW_FOREIGN are different claims"
        );
        assert_eq!(
            row(1).0,
            Some("superseded".into()),
            "the episode's earlier retry-block must close as superseded, not linger toward aborted"
        );
        assert_eq!(row(3).0, None, "bob's unrelated block is untouched");

        // Both clauses of the by-id attach query, pinned (amux-frustrations'
        // second sweep: dropping EITHER passed the whole 1171-test suite,
        // leaving the stale-marker guard documented-but-unenforced — the
        // comment on the query was quietly doing a test's job).
        //
        // Clause 1, `AND verdict='block'`: an id from a stale marker must not
        // close an ALLOW row that happens to share it.
        store
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO guard_verdicts (id, ts, session, dir, verdict, guard_version) \
                     VALUES (4, ?1, 'alice', '/repo', 'allow', 6)",
                    rusqlite::params![now_epoch() - 10.0],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let (code, body) = call(
            "alice",
            json!({"resolution": "proceeded", "basis": "declared",
                   "override": "verified_solo", "verdict_id": 4}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            body.0["attached"], false,
            "an allow row must never take an outcome by id"
        );
        assert_eq!(row(4).0, None, "the allow row stays outcome-free");
        // Clause 2, `AND resolution IS NULL`: a resolved block must not be
        // closed twice — a late or duplicate report must not overwrite the
        // outcome that already attached.
        let (code, body) = call(
            "alice",
            json!({"resolution": "trimmed", "basis": "observed", "verdict_id": 2}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            body.0["attached"], false,
            "a resolved block must refuse a second outcome"
        );
        assert_eq!(
            row(2),
            (
                Some("proceeded".into()),
                Some("verified_solo".into()),
                Some("marker".into())
            ),
            "the first outcome survives — a duplicate report must not rewrite history"
        );
    }

    /// AMUX-3446, rebuilt from the incident's own bytes: my staged diff for
    /// 7797e45 carried MY row (present in my Edit new_string) and DESKTOP's
    /// row (present in nobody's — their records had expired). Content
    /// accounting names exactly the swept line, and it never consulted a peer
    /// record, which is the property the card demands. Trivial lines are
    /// auto-accounted so braces cannot drown the signal.
    #[test]
    fn content_accounting_names_the_swept_peer_hunk_without_peer_records() {
        let added = vec![
            r#"    RouteEntry { path: "/api/connectors/accounts", methods: &["GET"] },"#
                .to_string(),
            r#"    RouteEntry { path: "/api/reclaim/skipped", methods: &["GET", "DELETE"] },"#
                .to_string(),
            "}".to_string(), // trivial: auto-accounted
        ];
        let my_edit_content = r#"
    RouteEntry { path: "/api/connectors", methods: &["GET"] },
    RouteEntry { path: "/api/connectors/accounts", methods: &["GET"] },
    RouteEntry { path: "/api/connectors/{id}/credentials", methods: &["POST"] },
"#;
        let missing = unaccounted_added_lines(&added, my_edit_content);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].contains("/api/reclaim/skipped"), "{missing:?}");
        // Everything accounted -> silence (the check CAN pass).
        let all_mine = unaccounted_added_lines(&added[..1], my_edit_content);
        assert!(all_mine.is_empty(), "{all_mine:?}");
    }

    /// AF-342. The mixed-edit file is the one this decision exists for, and it
    /// is the shape the harness PRODUCES: bypass-permissions sessions are told
    /// to prefer Bash, but a file still gets created with Write, so `own` has
    /// content for it and every later sed/heredoc line looks unaccounted.
    /// Commit 40fa0ce0 printed 93 such lines across three files with no peer
    /// anywhere near them.
    ///
    /// The two `true` arms must stay DISTINCT. Collapsing Undecidable into
    /// Check is the bug being fixed; collapsing it into Skip would be worse,
    /// because the payload would then be silent about a probe that did not
    /// run, which is the measured/n_considered failure (AF-320) one layer up.
    #[test]
    fn mixed_edit_files_are_undecidable_not_unaccounted() {
        // Content record PARTIAL (created with Write, then changed by
        // something that records none), nobody else near it: the AF-342
        // shape, and the only arm that got quieter.
        assert_eq!(
            line_accounting_mode(true, true, false),
            LineAccounting::Undecidable,
            "a file only this session wrote, with a partial content record, cannot be line-accounted"
        );
        // The check's REAL target must stay live: a peer's hunk riding my
        // `git add` moves no mtime inside MY observed window, so firsthand
        // content with no observed write of mine is still fully checked.
        // If this arm ever stops being Check, 7797e45 can recur silently.
        assert_eq!(
            line_accounting_mode(true, false, false),
            LineAccounting::Check,
            "the peer-hunk shape must still be checked"
        );
        // THE ARM THAT KEEPS THE SUPPRESSION HONEST, and the one the
        // 78009d90 sweep makes non-negotiable. An observed record is an mtime,
        // not an authorship proof: a peer writing during my window enters MY
        // observed set (seen live 2026-08-30, a peer's browser.rs write landed
        // in this session's records 59s later). Suppressing on my observed
        // record alone would hide the line detail in precisely the case it is
        // most wanted — a contested path — which is the case where ts-gke
        // swept 87 lines of a peer's work past this warning. So a path a peer
        // also claims stays fully checked.
        assert_eq!(
            line_accounting_mode(true, true, true),
            LineAccounting::Check,
            "a path a peer also claims keeps its line detail, noise and all"
        );
        // Pre-existing AMUX-3446 behaviour, unchanged: an all-shell file has
        // no content to compare against and is skipped without a claim.
        for peer in [true, false] {
            assert_eq!(
                line_accounting_mode(false, true, peer),
                LineAccounting::Skip
            );
            assert_eq!(
                line_accounting_mode(false, false, peer),
                LineAccounting::Skip
            );
        }
    }

    /// AF-343. The staged-guard writes tokens lifted out of a bash command to a
    /// LOG FILE, so anything a lane typed can land there. Measured on the live
    /// box before the fix: 192 `mxp_sk_` secrets in server-rs.log and 454 in its
    /// rotation, 96 of them on WARN lines, because a command starting with
    /// `KEY="..."` makes the whole assignment the first token and the first
    /// token is logged as the "verb".
    ///
    /// The token shape here is the one that actually appeared, not an invented
    /// one. The key body is synthetic.
    #[test]
    fn inferred_warn_fields_redact_a_secret_lifted_from_a_command() {
        let leaky = "MXPKEY=\"mxp_sk_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"";
        let (base, verb, blocked) = inferred_warn_fields("notes.md", leaky, leaky);
        for (name, got) in [("verb", &verb), ("blocked_by", &blocked)] {
            assert!(
                !got.contains("mxp_sk_AAAA"),
                "{name} still carries the key body: {got}"
            );
        }
        // And the field must still SAY something: a redactor that blanked the
        // line would pass the assertion above while destroying the diagnostic
        // this WARN exists to provide.
        assert!(
            verb.contains("MXPKEY"),
            "the non-secret part must survive: {verb}"
        );
        // An ordinary token is untouched, or every WARN becomes unreadable.
        assert_eq!(base, "notes.md");
        let (_, plain, _) = inferred_warn_fields("a", "sed", "sed");
        assert_eq!(plain, "sed");
    }

    /// AF-342 second iteration, THE CELL THAT CAN ACTUALLY FAIL ON THE BUG.
    /// The sibling below pins the ordering property of the SET; this pins the
    /// DERIVATION, and only this one turns red when `peer_authored_content`
    /// goes back to reading `theirs`. That distinction is the entire lesson of
    /// v1: four green cells over a correct pure function, a one-line call site
    /// nobody could test, and a fix that did nothing in production.
    #[test]
    fn observed_line_accounting_advice_does_not_claim_the_requester_wrote_it() {
        let (mode, row) = line_accounting_diagnostic(
            "research/ops-success-results-20260907.md",
            2000.0,
            true,
            Some(1500.0),
            false,
        );
        assert_eq!(mode, LineAccounting::Undecidable);
        let row = row.expect("uncertainty must be visible on the wire");
        assert_eq!(row["observed_write_age_s"], 500);
        assert_eq!(row["establishes_ownership"], false);
        assert_eq!(row["provenance"], "observed");
        let why = row["why_undecidable"].as_str().unwrap();
        assert!(why.contains("writer is unknown"), "{why}");
        assert!(
            !why.contains("you also wrote"),
            "the incident's false authorship assertion: {why}"
        );

        // A real peer content record keeps line accounting active even when
        // the requester also saw the mtime. Merely observing a write must not
        // suppress the peer-hunk protection or produce an uncertainty escape.
        let (mode, row) = line_accounting_diagnostic(
            "research/ops-success-results-20260907.md",
            2000.0,
            true,
            Some(1500.0),
            true,
        );
        assert_eq!(mode, LineAccounting::Check);
        assert!(row.is_none());
        let (mode, row) = line_accounting_diagnostic("own.rs", 2000.0, true, None, false);
        assert_eq!(mode, LineAccounting::Check);
        assert!(row.is_none());
    }

    #[test]
    fn peer_content_is_not_peer_mtime() {
        let path = "/repo/shared.rs".to_string();
        let mut inputs = GuardInputs::default();
        // Phantom co-editor: a peer's Bash window caught a write, no transcript.
        apply_observed(
            &mut inputs,
            &HashMap::new(),
            &[("peer".to_string(), HashMap::from([(path.clone(), 100.0)]))],
            &[],
        );
        assert!(
            !peer_authored_content(&inputs, &path),
            "an observed mtime must NOT count as a peer authoring content, or the \
             Undecidable arm goes inert on every actively-edited path in the fleet"
        );
        // Path-specific inferred commands still enter `theirs` without
        // recorded content; this control keeps that remaining distinction live.
        let inferred = peer_inferred("shared.rs", "peer", 100.0);
        assert!(!peer_authored_content(&inferred, &path));
        // And the real thing still counts: a peer with a transcript record.
        let mut real = GuardInputs::default();
        real.theirs_transcript.insert(path.clone());
        real.theirs.insert(path.clone(), ("peer".into(), 100.0));
        assert!(
            peer_authored_content(&real, &path),
            "a peer transcript record MUST still gate the check on, or the \
             7797e45 peer-hunk case loses its line detail"
        );
    }

    /// AF-342, second iteration, and the cell that would have caught the first
    /// one being INERT. The pure decision above was correct and fully tested;
    /// what was wrong was the DERIVATION of `peer_claims` at the call site,
    /// which read `theirs` and so counted a bare mtime as a peer authoring
    /// content. On a 52-lane shared checkout a peer's Bash window catches
    /// nearly every actively-edited path, so that arm stayed on everywhere and
    /// the fix did nothing in production while every unit test passed.
    ///
    /// MOS-33 separates observations from all named ownership maps. Both
    /// the content and ownership sets must stay free of bare observations.
    #[test]
    fn apply_observed_never_writes_the_peer_transcript_set() {
        let path = "/repo/shared.rs".to_string();
        let mut inputs = GuardInputs::default();
        let theirs_obs = vec![("peer".to_string(), HashMap::from([(path.clone(), 100.0)]))];
        apply_observed(&mut inputs, &HashMap::new(), &theirs_obs, &[]);
        let v = classify(&[pair("shared.rs")], 2000.0, 3600.0, &inputs);
        assert!(v.foreign.is_empty());
        assert_eq!(v.unclaimed.len(), 1);
        assert_eq!(v.observations.len(), 1);
        assert_eq!(v.observations[0]["observers"][0]["session"], "peer");
        assert!(!inputs.theirs_firsthand.contains(&path));
        assert!(!inputs.theirs.contains_key(&path));
        assert!(!inputs.theirs_transcript.contains(&path));
    }

    /// MG-1484: a restore writes bytes equal to a committed ref — an edit
    /// record with no authored content. The command classifier must separate
    /// pure restores from anything that also AUTHORS.
    #[test]
    fn restore_only_commands_are_recognized_and_mixed_ones_are_not() {
        for cmd in [
            "git checkout origin/main -- docs/api-reference/openapi.json",
            "git restore --source=origin/main frustrations.md",
            "git checkout -- src/lib.rs",
            "cd /repo && git checkout origin/main -- a.md b.md",
            "git -C /repo checkout origin/main -- f.md && git status",
        ] {
            assert!(
                is_restore_only_command(cmd),
                "should be restore-only: {cmd}"
            );
        }
        for cmd in [
            // The incident's own remedy paragraph names this shape: restore
            // then author. The sed half is authored content.
            "git checkout origin/main -- f.md && sed -i 's/a/b/' f.md",
            "sed -i 's/a/b/' f.rs",
            "git commit -m x",
            "git checkout origin/main -- f.md > out.log",
            "head -3 f.md", // pure read, restores nothing
        ] {
            assert!(
                !is_restore_only_command(cmd),
                "should NOT be restore-only: {cmd}"
            );
        }
    }

    /// MG-1484 wording: a restore-provenance path must never read as "WORK at
    /// risk" — the remedy that line prescribes operates on an empty set.
    #[test]
    fn a_restore_only_touch_is_never_reported_as_work_at_risk() {
        let (line, at_risk) =
            victim_path_line("docs/openapi.json", &PathFate::AtRisk, "restore", "me");
        assert!(!at_risk, "a restore carries no authored content");
        assert!(line.contains("RESTORE"), "{line}");
        assert!(!line.contains("CHECK THIS ONE"), "{line}");
        // Authored content stays the loud case.
        let (line, at_risk) = victim_path_line("src/lib.rs", &PathFate::AtRisk, "firsthand", "me");
        assert!(at_risk);
        assert!(line.contains("CHECK THIS ONE"), "{line}");
        // Settled and absorbed keep their calm wording regardless.
        let (line, at_risk) = victim_path_line(
            "a.rs",
            &PathFate::SettledByOwner("abc123".into()),
            "restore",
            "me",
        );
        assert!(!at_risk);
        assert!(line.contains("nothing at risk"), "{line}");
        // AMUX-3445: landed-on-origin is a receipt, never a warning.
        let (line, at_risk) = victim_path_line(
            "g.rs",
            &PathFate::LandedOnOrigin("def456".into()),
            "firsthand",
            "me",
        );
        assert!(!at_risk, "identical-to-origin cannot be at risk");
        assert!(
            line.contains("origin/main") && line.contains("def456"),
            "{line}"
        );
    }

    /// MG-1484: the foreign verdict carries the owner's claim PROVENANCE so
    /// every consumer (victim notice, nudges, external tripwires) can say
    /// "you restored this" instead of "you edited this".
    /// AMUX-3778: an OBSERVED claim must not be described as a recorded write.
    ///
    /// MOS-33 stops fresh observations becoming ownership verdicts. Older
    /// persisted notices still need honest rendering, with recorded-write and
    /// restore controls retaining their stronger provenance.
    #[test]
    fn an_observed_claim_reads_as_circumstantial_and_a_firsthand_one_does_not() {
        let mut inp = GuardInputs::default();
        let p = "/repo/customers/humongous/pipeline/s04_faces.py".to_string();
        apply_observed(
            &mut inp,
            &HashMap::new(),
            &[("reader".to_string(), HashMap::from([(p.clone(), 1000.0)]))],
            &[],
        );
        let v = classify(
            &[("s04_faces.py".to_string(), p.clone())],
            2000.0,
            3600.0,
            &inp,
        );
        assert!(v.foreign.is_empty());
        assert_eq!(v.observations[0]["provenance"], "observed");

        // Historical persisted notices can still carry observed provenance.
        let (line, at_risk) = victim_path_line("s04_faces.py", &PathFate::AtRisk, "observed", "me");
        assert!(
            at_risk,
            "it is still flagged — under-warning is the expensive direction"
        );
        assert!(
            line.contains("OBSERVED"),
            "the notice must say how the claim was learned: {line}"
        );
        assert!(
            !line.contains("the WORK ITSELF is at risk"),
            "and must not assert a recorded write it does not have: {line}"
        );

        // CONTROL 1: a genuine firsthand edit still warns at FULL strength.
        // Without this the fix could have defanged the guard and every
        // assertion above would still pass — the acceptance criterion that
        // matters most on AMUX-3778.
        let mut inp2 = GuardInputs::default();
        inp2.theirs_firsthand.insert(p.clone());
        assert_eq!(provenance_of(&inp2, &p), "firsthand");
        let (line2, at_risk2) =
            victim_path_line("s04_faces.py", &PathFate::AtRisk, "firsthand", "me");
        assert!(at_risk2);
        assert!(
            line2.contains("the WORK ITSELF is at risk"),
            "a recorded edit must keep the loud line: {line2}"
        );

        // CONTROL 2: restore still wins over both, or the new arm has silently
        // reordered a case that was already correct.
        let mut inp3 = GuardInputs::default();
        inp3.theirs_restore.insert(p.clone());
        inp3.theirs_firsthand.insert(p.clone());
        assert_eq!(provenance_of(&inp3, &p), "restore");
    }

    #[test]
    fn foreign_verdicts_carry_the_owners_claim_provenance() {
        let mut g = peer_wrote("f.md", "alice", 1000.0);
        g.theirs_restore.insert("/repo/f.md".into());
        let v = classify(&[pair("f.md")], 2000.0, 3600.0, &g);
        assert_eq!(v.foreign.len(), 1, "{:?}", v.foreign);
        assert_eq!(v.foreign[0]["provenance"], serde_json::json!("restore"));
        // Without the restore mark, a firsthand claim reads firsthand.
        let g2 = peer_wrote("f.md", "alice", 1000.0);
        let v2 = classify(&[pair("f.md")], 2000.0, 3600.0, &g2);
        assert_eq!(v2.foreign[0]["provenance"], serde_json::json!("firsthand"));
    }

    /// AMUX-3436: shared rows carry the COMMITTER's edit age, so the nudge can
    /// ask owner_committed_since whether that edit is already settled — the
    /// input the settled-mine demotion runs on.
    #[test]
    fn shared_rows_carry_the_committers_edit_age() {
        let mut g = peer_wrote("f.md", "alice", 1000.0);
        g.mine.insert("/repo/f.md".into(), 1500.0);
        g.mine_firsthand.insert("/repo/f.md".into());
        let v = classify(&[pair("f.md")], 2000.0, 3600.0, &g);
        assert_eq!(
            v.shared.len(),
            1,
            "both firsthand -> shared: {:?}",
            v.foreign
        );
        assert_eq!(v.shared[0]["mine_age_secs"], serde_json::json!(500));
    }

    /// AF-126: the WARN must name the segment that FAILED the read test, not
    /// the first segment — `verb=cd` on 6,173 of 10,722 retained lines read
    /// as ~75% false co-authorship until the function was consulted. And a
    /// comment segment must never force a command non-read: with the mtime
    /// gate, that minted records off a PEER's concurrent write (measured
    /// live, a 73/539 false-CONTESTED reconcile).
    #[test]
    fn the_blocking_segment_is_named_and_comments_never_force_non_read() {
        // The histogram's top shape: cd leads, sed blocks.
        assert_eq!(
            first_blocking_verb("cd /repo && sed -i 's/a/b/' f.rs").as_deref(),
            Some("sed")
        );
        // Pure read -> no blocker (this command mints nothing anyway).
        assert_eq!(first_blocking_verb("cd /repo && cat f.rs | head -3"), None);
        // Redirection is the blocker when every verb reads.
        assert_eq!(
            first_blocking_verb("cat template > out.md").as_deref(),
            Some("redirect")
        );
        // Git write subcommand named with its verb.
        assert_eq!(
            first_blocking_verb("cd x && git commit -m y").as_deref(),
            Some("git-commit")
        );
        // Comment segments are skipped: this command is a pure read despite
        // `#` and would previously have minted off a peer's concurrent mtime.
        assert!(is_pure_read_command("# note\ncat frustrations.md"));
        assert_eq!(first_blocking_verb("# note\ncat frustrations.md"), None);
        // ...but a comment plus a real write still blocks, named correctly.
        assert_eq!(
            first_blocking_verb("# note\nsed -i 's/a/b/' f.rs").as_deref(),
            Some("sed")
        );
    }

    /// The other half of the discriminator, and the anti-regression guarantee:
    /// a real inferred WRITE (the case the mechanism exists for) is NOT pure-read,
    /// so it still falls through to the mtime gate and keeps attributing.
    #[test]
    fn writers_and_unrecognized_commands_fall_through() {
        for cmd in [
            "sed -i 's/a/b/' f.rs",
            "cat template > out.md",
            "echo hi >> log.txt",
            "cmd &> out.log",
            "cp a.txt b.txt",
            "mv x.md y.md",
            "tee report.md",
            "python3 - <<'PY'\nopen('x.md','w')\nPY",
            "head foo.md && sed -i s/a/b/ bar.rs",
            "sudo head secret.md",
        ] {
            assert!(!is_pure_read_command(cmd), "should NOT be pure read: {cmd}");
        }
    }

    /// AMUX-3128 RECURRED (gtm-ticker): a careful VERIFIER reads a digest with
    /// AMUX-3822: a heredoc body is DATA, and tokenising it as shell made the
    /// WARN report the reporter's own prose as a shell verb.
    ///
    /// THE SPECIMEN IS THIS REPO'S PRESCRIBED COMMIT FORM. CLAUDE.md tells
    /// every lane to write commit messages with `git commit -F` and a heredoc,
    /// and conventional-commit subjects are parenthesised by convention — so
    /// `fix(board-drive): ...` split at the `(` and yielded `fix`. Four of the
    /// eight `inferred-edit` WARNs on 2026-08-28 were commit subjects.
    #[test]
    fn a_heredoc_body_is_not_tokenised_as_shell() {
        let cmd = "cat > /tmp/msg.txt <<'EOF'\n\
                   fix(board-drive): `done` is a resting place, not a debt\n\
                   feat(x): another line\n\
                   EOF\n\
                   git commit -F /tmp/msg.txt";
        let stripped = strip_heredoc_bodies(cmd);
        assert!(
            !stripped.contains("fix(board-drive)"),
            "body must be gone: {stripped}"
        );
        // THE OPENER SURVIVES. `cat > f <<EOF` is a real write and must still
        // read as one — dropping the whole line would turn a write into a
        // silent no-op, which is the opposite and worse failure.
        assert!(
            stripped.contains("cat > /tmp/msg.txt"),
            "the opener is command: {stripped}"
        );
        assert!(
            stripped.contains("git commit"),
            "and so is everything after the terminator"
        );
        // The verb must no longer be a word from the message.
        let v = first_blocking_verb(cmd).unwrap_or_default();
        assert_ne!(v, "fix", "the commit subject is not a shell verb");
        assert_ne!(v, "feat");

        // CONTROLS.
        // 1. A herestring has no body; treating it as a heredoc would swallow
        //    the rest of the command and hide real writes.
        let hs = "grep -q x <<< \"$VAR\"\ncat > f.md";
        assert!(
            strip_heredoc_bodies(hs).contains("cat > f.md"),
            "`<<<` is not a heredoc"
        );
        // 2. Quoted, unquoted and dash forms all parse.
        assert_eq!(heredoc_delimiter("cat <<'PY'").as_deref(), Some("PY"));
        assert_eq!(heredoc_delimiter("cat <<\"PY\"").as_deref(), Some("PY"));
        assert_eq!(heredoc_delimiter("cat <<PY").as_deref(), Some("PY"));
        assert_eq!(heredoc_delimiter("cat <<-PY").as_deref(), Some("PY"));
        assert_eq!(heredoc_delimiter("cat <<< x"), None);
        assert_eq!(heredoc_delimiter("echo hello"), None);
        // 3. A command with NO heredoc must be unchanged, or the stripper is
        //    silently rewriting every command it sees.
        let plain = "cd /repo && python3 -c 'open(\"x\",\"w\")'";
        assert_eq!(strip_heredoc_bodies(plain), plain);
    }

    /// AF-452: `verdict=READ verb` was reachable ONLY as an artifact.
    ///
    /// All 17 rows it ever produced were `blocked_by=status` from quoted prose,
    /// each announcing itself as the specimen AMUX-2841 was parked on. Both
    /// arms below, because the fix must not become a deletion: arm 1 kills the
    /// false positive, arm 2 fails if the read arm was removed rather than
    /// reordered.
    #[test]
    fn a_bare_git_read_token_is_an_artifact_and_says_so() {
        // ARM 1 — the artifact. A REAL git read never reaches the field.
        assert_eq!(
            first_blocking_verb("cd /repo && git status"),
            None,
            "a real `git status` is a pure read and names no blocking verb, so a \
             `status` in blocked_by cannot have come from one",
        );
        // ...but quoted DATA is tokenised as shell, so a bare one does reach it.
        assert_eq!(
            first_blocking_verb("echo \"checking\nstatus of the run\"").as_deref(),
            Some("status"),
            "the newline inside the quoted string splits it into a segment whose \
             first token is a bare `status` — this is the live defect",
        );
        let v = inferred_edit_verdict("status");
        assert!(
            v.contains("BARE git read subcommand") && v.contains("NOT a specimen"),
            "a bare git-read token must be reported as an artifact, got: {v}",
        );
        assert!(
            !v.contains("specimen AMUX-2841 wants"),
            "the artifact must not claim to be AMUX-2841's specimen",
        );

        // ARM 2 — the read arm still exists. Reordering must not delete it.
        // (`cat` cannot reach blocked_by today either, which is AF-452's larger
        // finding; the arm is kept so a future tokeniser fix has it to reach.)
        assert!(
            inferred_edit_verdict("cat").contains("specimen AMUX-2841 wants"),
            "a genuine read verb must still classify as the specimen case",
        );
        // And the other two arms are untouched.
        assert!(inferred_edit_verdict("redirect").contains("output redirection"));
        assert!(inferred_edit_verdict("kubectl").contains("not classifiable"));
    }

    /// The WARN must state the verdict it can support, not hand the reader a
    /// token to classify (AMUX-3822). `unknown` is a real third answer.
    #[test]
    fn the_read_verb_vocabulary_separates_classifiable_from_unmeasured() {
        assert!(
            is_known_read_verb("cat"),
            "a read verb is the specimen case"
        );
        assert!(
            is_known_read_verb("blame"),
            "git read subcommands count too"
        );
        // THE CONTROLS: neither a write verb nor a commit-subject word may
        // classify as a read, or the WARN would name the wrong verdict.
        assert!(
            !is_known_read_verb("fix"),
            "a commit subject word is not a verb"
        );
        assert!(!is_known_read_verb("feat"));
        assert!(!is_known_read_verb("cp"), "a write verb is not a read verb");
    }

    /// `git show` / `git log --stat` / `git diff` / `git grep` / `git blame`, whose
    /// verb is `git` (absent from READ_ONLY_VERBS), so each minted an inferred edit
    /// and flagged the reader as co-author — blocking the committer and PUNISHING
    /// verification (the harder they check, the more they block; trains to GN=1).
    /// The exact commands the reporting verifier uses lead this list; git WRITES
    /// must still fall through so a real mutation keeps its attribution.
    #[test]
    fn git_read_subcommands_attribute_nothing_but_writes_fall_through() {
        for cmd in [
            "git show HEAD:digests/2026-08-15.md",
            "git log --stat -- digests/2026-08-15.md",
            "git diff HEAD~1 -- digests/2026-08-15.md",
            "git grep -n breach digests/",
            "git blame digests/2026-08-15.md",
            "git -C /repo show abc123",
            "git --no-pager log --oneline -5",
            "git cat-file -p HEAD:a.md",
            "git show X | grep -n row",
        ] {
            assert!(
                is_pure_read_command(cmd),
                "git read should attribute nothing: {cmd}"
            );
        }
        for cmd in [
            "git add digests/2026-08-15.md",
            "git commit -m x",
            "git checkout -- digests/2026-08-15.md",
            "git reset --hard HEAD",
            "git restore digests/2026-08-15.md",
            "git apply patch.diff",
            "git stash pop",
            "git",
            "git show X && git add Y",
        ] {
            assert!(
                !is_pure_read_command(cmd),
                "git write/unknown must fall through: {cmd}"
            );
        }
    }

    #[test]
    fn output_redirection_is_a_write_but_fd_dup_is_not() {
        assert!(has_output_redirection("echo x > f.txt"));
        assert!(has_output_redirection("cat a >> b"));
        assert!(has_output_redirection("cmd &> out.log"));
        assert!(has_output_redirection("foo > $LOG"));
        assert!(!has_output_redirection("make 2>&1"));
        assert!(!has_output_redirection("cmd >&2"));
        assert!(!has_output_redirection("head -40 digests/x.md"));
        assert!(!has_output_redirection("ls -t digests/"));
    }

    /// THE FIRING PATH. A staged file a peer wrote and this session never
    /// touched must BLOCK — this is the case the guard exists for and the case
    /// that has been silently unenforced since the cutover.
    #[test]
    fn peer_edited_path_blocks() {
        let inp = peer_wrote("amux-server.py", "peer-lane", 1000.0);
        let v = classify(&[pair("amux-server.py")], 1600.0, 21600.0, &inp);
        assert_eq!(v.foreign.len(), 1, "a peer's staged file MUST block");
        assert_eq!(v.foreign[0]["owner"], json!("peer-lane"));
        assert_eq!(v.foreign[0]["age_secs"], json!(600));
        // The `why` must not assert a claim the committer does not have. This
        // assertion failed on the first cut — python's wording said "your claim
        // is inferred" even with an EMPTY claim set — which is what the message
        // is for: telling the reader what was actually compared.
        let why = v.foreign[0]["why"].as_str().unwrap();
        assert!(
            why.contains("no edit record on this path"),
            "misleading why: {why}"
        );
        assert!(
            why.contains("edit records, not the staged diff"),
            "why: {why}"
        );
        assert!(v.shared.is_empty() && v.unclaimed.is_empty());
    }

    /// A staged DELETION of a peer's file blocks identically — the path no
    /// longer exists on disk, which is why `realpath` must not require it to.
    #[test]
    fn peer_deleted_path_still_blocks() {
        let inp = peer_wrote("gone.rs", "peer-lane", 1500.0);
        let v = classify(&[pair("gone.rs")], 1600.0, 21600.0, &inp);
        assert_eq!(
            v.foreign.len(),
            1,
            "a staged deletion of a peer's file MUST block"
        );
    }

    /// AF-19, the regression that let 762e06e through: an INFERRED self-claim (a
    /// Bash command whose mtime move coincided with the peer's write) must not
    /// outrank a peer's first-hand write. Reconciled with AF-27: the real 762e06e
    /// is a TIE — the inferred claim IS the peer's concurrent write, same mtime
    /// event, so committer_ts == peer_ts. A claim no fresher than the peer's does
    /// not prove ownership, so the tie still BLOCKS. (The original fixture used a
    /// clearly-fresher committer, which AF-27 showed is a different case that must
    /// NOT block — see `a_clearly_fresher_self_edit_beats_a_stale_firsthand_peer`.)
    /// AF-156: the OUTDATED HOOK remedy must be runnable BY ITS AUDIENCE.
    ///
    /// The old constant `scripts/install-hooks.sh` resolved for nobody who
    /// received it — every one of 272 warnings in a day came from lanes under
    /// /Users/owner/Dev/mixpeek, where that path does not exist. The remedy must
    /// therefore carry the TARGET DIR (install-hooks.sh's foreign-checkout mode,
    /// which never writes the other repo's pre-commit).
    ///
    /// The second cell is the one that matters: with no AMUX_REPO the string
    /// must be VISIBLY unfilled, not a plausible relative path that silently
    /// resolves to nothing. A remedy that looks runnable and is not costs the
    /// reader the attempt, which is worse than printing none.
    #[test]
    fn the_outdated_hook_remedy_names_the_target_dir_and_never_fakes_a_path() {
        let d = "/Users/owner/Dev/mixpeek/server/mvs";
        // SAFETY: single-threaded unit test, restored below.
        let prev = std::env::var("AMUX_REPO").ok();
        std::env::set_var("AMUX_REPO", "/Users/owner/Dev/amux");
        let r = super::outdated_hook_remedy(d);
        assert_eq!(
            r,
            format!("/Users/owner/Dev/amux/scripts/install-hooks.sh {d}")
        );
        assert!(
            r.contains(d),
            "the remedy must name the dir it is fixing: {r}"
        );

        std::env::remove_var("AMUX_REPO");
        let bare = super::outdated_hook_remedy(d);
        assert!(
            bare.starts_with("<your amux checkout>"),
            "with no AMUX_REPO the path must be visibly unfilled, not a plausible \
             relative path that resolves nowhere: {bare}"
        );
        assert!(
            bare.contains(d),
            "and it must still name the target dir: {bare}"
        );
        match prev {
            Some(v) => std::env::set_var("AMUX_REPO", v),
            None => std::env::remove_var("AMUX_REPO"),
        }
    }

    #[test]
    fn inferred_self_claim_no_fresher_than_the_peer_still_blocks() {
        let mut inp = peer_wrote("test_x.py", "peer-lane", 1000.0);
        inp.mine.insert("/repo/test_x.py".into(), 1000.0); // inferred, same instant as the peer
        let v = classify(&[pair("test_x.py")], 1600.0, 21600.0, &inp);
        assert_eq!(
            v.foreign.len(),
            1,
            "an inferred self-claim no fresher than the peer must still block"
        );
        assert!(v.foreign[0]["why"]
            .as_str()
            .unwrap()
            .contains("your claim is inferred"));
    }

    /// AF-27: the committer's OWN edit is clearly fresher than the peer's stale
    /// first-hand one (real case: committer 23.8s ago, peer 14,355s / 4h ago). The
    /// committer edited AFTER the peer and owns the current content, so this must
    /// be SHARED (warned), never foreign. amux-frustrations' per-path forensic
    /// isolated exactly this shape — 6 of 405 verdicts (in_mine=true,
    /// in_firsthand=false, committer fresher) — from the 399 true positives.
    #[test]
    fn a_clearly_fresher_self_edit_beats_a_stale_firsthand_peer() {
        let mut inp = peer_wrote("hand_raiser.py", "peer-lane", 1000.0); // peer, older
        inp.mine.insert("/repo/hand_raiser.py".into(), 1580.0); // committer, clearly fresher
        let v = classify(&[pair("hand_raiser.py")], 1600.0, 21600.0, &inp);
        assert!(
            v.foreign.is_empty(),
            "a clearly fresher self-edit must not block: {:?}",
            v.foreign
        );
        assert_eq!(v.shared.len(), 1, "it is shared (warned), not foreign");
        assert_eq!(v.shared[0]["peer"], json!(true));
    }

    /// AF-27 margin (amux-frustrations forensic): the one coincident near-tie was
    /// 0.2s, a sign that flips across the disk-mtime/transcript-ts clocks. A self
    /// edit fresher by LESS than the skew margin is not meaningfully fresher and
    /// must STILL block — else the 762e06e tie reopens on the next coincident write.
    #[test]
    fn a_within_skew_fresher_self_edit_still_blocks() {
        let mut inp = peer_wrote("coincident.rs", "peer-lane", 1000.0);
        // Fresher by (margin - 1)s — inside the skew, so it does NOT count.
        inp.mine.insert(
            "/repo/coincident.rs".into(),
            1000.0 + RECENCY_SKEW_MARGIN_S - 1.0,
        );
        let v = classify(&[pair("coincident.rs")], 1600.0, 21600.0, &inp);
        assert_eq!(
            v.foreign.len(),
            1,
            "a within-skew freshness lead must still block"
        );
    }

    /// The legitimate claim: both sessions really edited it. Warned, never
    /// blocked — blocking would deadlock a genuinely shared file.
    #[test]
    fn firsthand_on_both_sides_is_shared_not_foreign() {
        let mut inp = peer_wrote("shared.rs", "peer-lane", 1000.0);
        inp.mine.insert("/repo/shared.rs".into(), 1200.0);
        inp.mine_firsthand.insert("/repo/shared.rs".into());
        let v = classify(&[pair("shared.rs")], 1600.0, 21600.0, &inp);
        assert!(v.foreign.is_empty());
        assert_eq!(v.shared.len(), 1);
        assert_eq!(v.shared[0]["peer"], json!(true));
    }

    /// AF-24: your OWN file with unstaged changes is not a co-edit. `peer`
    /// false is what stops the renderer inventing a session named "(unknown)".
    #[test]
    fn own_dirty_file_is_shared_without_a_phantom_peer() {
        let mut inp = GuardInputs::default();
        inp.mine.insert("/repo/mine.rs".into(), 1200.0);
        inp.mine_firsthand.insert("/repo/mine.rs".into());
        inp.dirty.insert("/repo/mine.rs".into());
        let v = classify(&[pair("mine.rs")], 1600.0, 21600.0, &inp);
        assert_eq!(v.shared.len(), 1);
        assert_eq!(v.shared[0]["peer"], json!(false));
        assert_eq!(v.shared[0]["owner"], json!("(unknown)"));
        assert_eq!(v.shared[0]["has_unstaged_changes"], json!(true));
    }

    /// THE BELT (AMUX-2443): staged, no record from anyone. Not blocked, but
    /// never silent — silence is what made 762e06e a sweep.
    #[test]
    fn unrecorded_path_blocks_because_unknown_is_not_safe() {
        // CONTRACT CHANGE, AC-355. This test previously asserted the opposite —
        // foreign empty, unclaimed populated, i.e. warn-and-ship — and it was
        // encoding the bug: "no session can account for this staged file" was
        // treated as safe because there was no owner to defer to. Two sweeps in
        // one day went through that gap, including the commit that was fixing
        // this guard's own notice.
        //
        // Kept and inverted rather than deleted, so the change of contract is
        // visible in the diff to anyone who wonders why unclaimed now blocks.
        // Blind cotenant present: this is the sweep case, and it must BLOCK.
        let blind = GuardInputs {
            blind_cotenant: true,
            ..Default::default()
        };
        let v = classify(&[pair("mystery.txt")], 1600.0, 21600.0, &blind);
        assert_eq!(
            v.foreign.len(),
            1,
            "an unattributable staged path must BLOCK"
        );
        assert_eq!(v.foreign[0]["path"], json!("mystery.txt"));
        assert_eq!(
            v.foreign[0]["owner"],
            json!(""),
            "no owner can be named — that IS the finding"
        );
        // The refusal must be actionable or it gets routed around: name the
        // escape and the exact diff command (the AMUX-2325 lesson).
        let why = v.foreign[0]["why"].as_str().unwrap();
        assert!(
            why.contains("AMUX_VERIFIED_SOLO"),
            "escape not named: {why}"
        );
        assert!(
            why.contains("git diff --cached"),
            "no way to check it: {why}"
        );
        assert!(
            why.contains("git diff HEAD") && why.contains("temporary index"),
            "{why}"
        );
        assert!(
            why.contains("empty diff is not ownership verification"),
            "{why}"
        );
        // It blocks via `foreign` specifically, because that is the only field
        // installed hooks act on (module docs). A new key would be ignored by
        // every hook already on disk.
        assert!(
            v.unclaimed.is_empty(),
            "must not ALSO sit in the non-blocking list"
        );

        // FULLY ATTRIBUTED checkout: nobody is hidden, so the same path is NOT a
        // sweep — it is most often the committer's own pre-window or generated
        // work. It stays a warning. Without this scoping the block adds a class
        // to a guard already refusing ~18/hour, which AMUX-2936 measured and
        // named as what gets the guard disabled outright.
        let clear = classify(
            &[pair("mystery.txt")],
            1600.0,
            21600.0,
            &GuardInputs::default(),
        );
        assert!(
            clear.foreign.is_empty(),
            "must NOT block when every cotenant is visible"
        );
        assert_eq!(
            clear.unclaimed.len(),
            1,
            "still disclosed, just not blocking"
        );
    }

    #[test]
    fn observation_uncertainty_reaches_the_wire_beside_real_and_blind_blockers() {
        for blind in [false, true] {
            let mut inputs = peer_wrote("authored.rs", "writer", 1000.0);
            inputs.blind_cotenant = blind;
            apply_observed(
                &mut inputs,
                &HashMap::new(),
                &[(
                    "reader".to_string(),
                    HashMap::from([
                        ("/repo/authored.rs".to_string(), 1500.0),
                        ("/repo/unclaimed.rs".to_string(), 1500.0),
                    ]),
                )],
                &[],
            );
            let v = Envelope {
                verdict: classify(
                    &[pair("authored.rs"), pair("unclaimed.rs")],
                    2000.0,
                    3600.0,
                    &inputs,
                ),
                ..Default::default()
            }
            .json();
            assert_eq!(v["observations"].as_array().unwrap().len(), 2);
            assert_eq!(v["observations"][0]["observers"][0]["session"], "reader");
            assert_eq!(v["observations"][0]["establishes_ownership"], false);
            assert_eq!(v["foreign"][0]["owner"], "writer");
            assert_eq!(v["foreign"][0]["provenance"], "firsthand");
            assert_eq!(
                v["foreign"].as_array().unwrap().len(),
                if blind { 2 } else { 1 }
            );
            if blind {
                assert_eq!(v["foreign"][1]["owner"], "");
            } else {
                assert_eq!(v["unclaimed"].as_array().unwrap().len(), 1);
            }
        }
    }

    /// The envelope shape the installed hooks parse. Every key on every path,
    /// including the short circuits: a hook reading `d["shared"]` gets `[]`.
    #[test]
    fn envelope_carries_every_key_the_hook_reads() {
        let v = Envelope {
            window: 21600.0,
            hook_outdated: true,
            ..Default::default()
        }
        .json();
        for k in [
            "ok",
            "foreign",
            "shared",
            "unclaimed",
            "observations",
            "cotenants",
            "window_secs",
        ] {
            assert!(
                v.get(k).is_some(),
                "missing key the installed hook reads: {k}"
            );
        }
        assert!(v["foreign"].is_array() && v["shared"].is_array() && v["unclaimed"].is_array());
        assert_eq!(v["observations"], json!([]));
        assert_eq!(v["undecided"], json!(false));
        assert_eq!(v["hook_outdated"], json!(true));
    }

    /// `undecided` must never look like a clean verdict.
    #[test]
    fn undecided_is_distinguishable_from_all_clear() {
        let v = Envelope {
            window: 21600.0,
            undecided: Some("cotenants unknown".into()),
            ..Default::default()
        }
        .json();
        assert_eq!(v["undecided"], json!(true));
        assert_eq!(v["reason"], json!("cotenants unknown"));
        assert!(v["foreign"].as_array().unwrap().is_empty());
    }

    /// `realpath` on a path that does not exist must still resolve its
    /// existing ancestors — otherwise staged deletions key differently from
    /// the transcript records and drop out of the comparison entirely.
    #[test]
    fn realpath_resolves_nonexistent_leaf() {
        let dir = std::env::temp_dir();
        let real_dir = dir.canonicalize().unwrap();
        let got = realpath(&dir.join("definitely-not-here-amux-guard.rs"));
        assert_eq!(
            got,
            real_dir
                .join("definitely-not-here-amux-guard.rs")
                .to_string_lossy()
        );
    }

    #[test]
    fn window_has_a_floor() {
        // py:19187: max(600, env). A tiny window would make almost everything
        // `unclaimed` and nothing `foreign` — a guard that never blocks.
        assert!(window_secs() >= WINDOW_FLOOR);
    }
}

#[cfg(test)]
mod cd_is_not_a_mutation {
    use super::*;

    /// AEAB-24. `cd` was missing from READ_ONLY_VERBS, and its absence silently
    /// undid the git-read exemption that AMUX-3128 added right above it.
    ///
    /// `is_pure_read_command` splits on `| ; & \n ( ) \``, takes the FIRST token of
    /// each segment as that segment's verb, and returns false the moment one verb
    /// is not read-only. So a leading `cd` — which cannot modify anything —
    /// decided the whole command, and `cd /repo && git show f` minted an inferred
    /// edit record naming the reader as co-author of a file they only inspected.
    ///
    /// That is the exact harm the git-read exemption exists to prevent, and its
    /// own comment says so: "the harder a peer checks your output, the more it
    /// blocks you, which trains toward GN=1 where the guard stops protecting
    /// anything." The exemption worked for a bare `git show` and was defeated by
    /// the most common prefix in this repo's workflow — 117 of 191 inferred-edit
    /// records in one 24h window had verb=cd.
    ///
    /// The SAFETY half of this test is the load-bearing half. Adding a verb to
    /// READ_ONLY_VERBS widens what the guard treats as harmless, and a widening
    /// that goes too far stops the guard protecting anything while leaving every
    /// other test green.
    #[test]
    fn cd_is_a_read_verb_but_never_launders_a_mutation() {
        // Reads that a leading `cd` used to misclassify.
        for cmd in [
            "cd /tmp",
            "cd /tmp && cat f.md",
            "cd /repo && git show origin/main:frustrations.md",
            "cd /repo && grep -n needle src/lib.rs",
        ] {
            assert!(is_pure_read_command(cmd), "should be a pure read: {cmd}");
        }

        // SAFETY — every one of these still mutates, and must still be attributed.
        // `cd` must not launder the mutation that follows it.
        for cmd in [
            "cd /tmp && echo hi > f.md",             // output redirection
            "cd /tmp && cat > f.md <<'EOF'\nx\nEOF", // heredoc write
            "cd /tmp && rm f.md",                    // non-read verb
            "cd /tmp && sed -i '' s/a/b/ f.md",      // in-place edit
            "cd /repo && git commit -am x",          // git WRITE subcommand
            "cd /repo && git add -A",
        ] {
            assert!(!is_pure_read_command(cmd), "must NOT be a pure read: {cmd}");
        }
    }
}

#[cfg(test)]
mod staged_seen_tests {
    use super::{record_staged_seen, staged_seen};

    /// AMUX-3837. The pair that turns an empty commit from a forensic
    /// reconstruction into a stated fact.
    #[test]
    fn what_the_hook_saw_is_scoped_recent_and_absent_rather_than_zero() {
        let now = 5_000_000.0;
        record_staged_seen("lane-a", "/repo/one", 3, now);
        record_staged_seen("lane-b", "/repo/one", 7, now);
        record_staged_seen("lane-a", "/repo/two", 1, now);

        assert_eq!(staged_seen("lane-a", "/repo/one", now, 300.0), Some(3));
        assert_eq!(
            staged_seen("LANE-A", "/repo/one", now, 300.0),
            Some(3),
            "lane name is case-folded"
        );
        // SCOPED BOTH WAYS. Another lane in the same checkout, and the same lane
        // in another checkout, are different commits — reading either as this
        // one's staged count would manufacture the discrepancy this detects.
        assert_eq!(staged_seen("lane-b", "/repo/one", now, 300.0), Some(7));
        assert_eq!(staged_seen("lane-a", "/repo/two", now, 300.0), Some(1));

        // NEVER MEASURED IS NOT ZERO. A lane that did not report must come back
        // None, or a missing measurement becomes evidence that nothing was
        // staged (ethos rule 4).
        assert_eq!(
            staged_seen("lane-c", "/repo/one", now, 300.0),
            None,
            "never reported"
        );
        assert_eq!(
            staged_seen("lane-a", "/repo/nope", now, 300.0),
            None,
            "different checkout"
        );

        // STALE IS ALSO NOT AN ANSWER. The window is a pre-commit build, so a
        // record from an hour ago belongs to a different commit entirely.
        assert_eq!(
            staged_seen("lane-a", "/repo/one", now + 301.0, 300.0),
            None,
            "past the window"
        );
        assert_eq!(
            staged_seen("lane-a", "/repo/one", now + 299.0, 300.0),
            Some(3),
            "inside it"
        );

        // A hook that genuinely saw nothing is Some(0), distinct from None.
        record_staged_seen("lane-d", "/repo/one", 0, now);
        assert_eq!(staged_seen("lane-d", "/repo/one", now, 300.0), Some(0));

        // Blank inputs record nothing rather than colliding on one key.
        record_staged_seen("", "/repo/one", 9, now);
        record_staged_seen("lane-e", "", 9, now);
        assert_eq!(staged_seen("", "/repo/one", now, 300.0), None);
        assert_eq!(staged_seen("lane-e", "", now, 300.0), None);
    }

    /// AMUX-2841: the read idiom the fleet is INSTRUCTED to use must not mint an
    /// inferred edit claim.
    ///
    /// `sed` is deliberately absent from READ_ONLY_VERBS because `sed -i`
    /// authors, so every `sed` fell through to the mtime gate. Meanwhile
    /// bypass-permissions sessions are told to "read files with cat, head, or
    /// sed -n", which is the same shape as the `head -40 digests/x.md` case
    /// that put the read-only exemption here in the first place: a lane reading
    /// a file while a peer writes it takes an inferred claim on it.
    ///
    /// The write routes are asserted individually because each is a separate
    /// way to author, and `-ni` and `s/a/b/w out` are the two a whitelist of
    /// `-n` alone would wave through. The reads at the end are the control: if
    /// they ever go false this test is broken rather than the code.
    #[test]
    fn sed_n_reads_but_every_sed_write_route_still_authors() {
        for w in [
            "sed -i 's/a/b/' foo.rs",
            "sed -ni 's/a/b/p' foo.rs",
            "sed -i.bak 's/a/b/' foo.rs",
            "sed --in-place 's/a/b/' foo.rs",
            "sed --in-place=.bak 's/a/b/' foo.rs",
            "sed -n 's/a/b/w out.txt' foo.rs",
            "sed -n '/re/w out.txt' foo.rs",
            "sed 's/a/b/' foo.rs",
            "sed -n '1,5p' foo.rs > out.txt",
            "cd /repo && sed -i 's/a/b/' foo.rs",
        ] {
            assert!(
                !super::is_pure_read_command(w),
                "sed write route classified as a pure read, so a real author would lose its \
                 attribution: {w}"
            );
        }
        for r in [
            "sed -n '1,50p' foo.rs",
            "cd /repo && sed -n '1,50p' foo.rs",
            "sed -n -e '1,50p' foo.rs",
            "head -40 foo.rs",
        ] {
            assert!(
                super::is_pure_read_command(r),
                "a pure read still mints an inferred edit claim on a file it only read: {r}"
            );
        }
    }
}
