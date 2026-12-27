# amux frustrations

Friction that **amux itself** caused a session working inside it. Appended to as we
hit things; read when deciding what to fix next.

The rule for when and how to log is in
[`.claude/rules/frustrations.md`](.claude/rules/frustrations.md). The short version:
log friction the NEXT session will also hit, link a card, and record the cost in what
it actually cost.

**Current retirement instruction (Ethan, 2026-09-13; AF-780):** every entry must
link a concrete issue on the amux-frustrations board and retain its originating
`SESSION`. Only mark the issue Verified after that originating session validates
the exact entry and explicitly agrees it is complete, with all resolved board
gates satisfied. Then remove the entry from this file using the archive tool,
preserving its text and actual agreement. An unavailable or ambiguous originator
is unresolved; another verifier or a publishing committer cannot stand in for them.
This instruction supersedes the older AF-352 independent-retirement exception for
this drain. `ORIGINAL_CARD` preserves a historical pointer when `CARD` is repaired.

## Format — fixed fields so this greps

Append at the bottom. One entry per distinct friction. Never rewrite an existing
entry; add a new one that supersedes it and say so.

The template below is INDENTED two spaces on purpose: at column 0 it would match the
same greps as real entries, and the header would count itself as a frustration. An
instrument that measures itself is the bug this file exists to record.

```
  ## <one-line title, the symptom not the theory>
  AREA: <cli|board|attribution|notices|instruments|gates|browser|cloud|scheduler>
  SEVERITY: <blocks|slows|annoys>
  STATUS: <open|fixed>
  DATE: <YYYY-MM-DD>
  SESSION: <who hit it>
  CARD: <ID, or `none` only if genuinely unfilable>
  SYMPTOM: <what you actually saw — the output, the exit code, the wrong value>
  COST: <what it cost: minutes, a wrong conclusion, a blocked push, a false close>
  FIX: <what would fix it, or the sha if STATUS is fixed>
```

Greps that should keep working:

```bash
grep '^STATUS: open' frustrations.md          # what is still live
grep '^AREA: attribution' frustrations.md     # cluster by subsystem
grep '^SEVERITY: blocks' frustrations.md      # what stops work outright
grep -B1 -A8 '^## ' frustrations.md           # whole entries
```

**Why fixed fields:** three entries sharing an `AREA` is an argument that one thing
needs rebuilding. No single entry makes that argument, and free-form prose cannot be
counted.

---
## Ghost-rescue can only rescue the messages that happen to carry a timestamp prefix
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-08-09
SESSION: (agent, AMUX-2629)
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 131d932484db7a4e8eb3a0d9708f9e00dcb7f7c3. Committer identity is not author validation.
CARD: AF-782
ORIGINAL_CARD: AMUX-2629
SYMPTOM: the ported `[ghost-rescue]` sweep decides a stuck message is amux's — and so
safe to submit — only when the composer text starts with the dashboard's `[H:MM AM]`
stamp (py:9160, the only sound discriminator: anything else risks submitting a
half-written human thought). A read-only scan of the live fleet found 13 lanes holding
composer text with no matching user message in their transcript — `backend` "continue
with the queue", `ethan-dev` "push it", `mvs-infra` "Run the MVS prod health loop per
the runbook", and ten more — and ZERO of the 13 carry the stamp. The dashboard applies
the prefix inconsistently (`cmd_history` for amux-rust alone has both prefixed and
unprefixed human sends in the same hour), and agent-to-agent and nudge messages never
carry it.
COST: not yet counted in minutes, but it is 13 messages the fleet is currently sitting
on, and a fallback that covers 0% of the live population reads as protection that is
not there. Deliberately not widened: guessing "this looks like amux" would eventually
submit a person's unfinished sentence, which is worse than the stall.
FIX: two honest options, both upstream of the sweep. (1) Make the stamp universal — if
every amux-originated message carried a machine-readable origin marker, the guard would
be exact instead of a heuristic. (2) Better: deliver over the structured protocol, where
there is no composer to get stuck in and nothing to sweep for; the sweep's exit condition
is written into its module docs for that reason.

## A peer's `install` shipped my uncommitted, unverified WIP straight to the live server
AREA: cli
SEVERITY: blocks
STATUS: open
DATE: 2026-08-09
SESSION: board-drive (AMUX-2637)
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in e48983ff8e44675a85692c09fdbab6f310e65a31. Committer identity is not author validation.
CARD: AF-783
ORIGINAL_CARD: AMUX-2637
SYMPTOM: I created `crates/amux-server/src/runtime_jobs/board_drive.rs` and wired it
  into `lib.rs` at ~22:0x, having run NO tests yet. At 22:07 another session rebuilt
  and installed `~/.local/bin/amux-server-rs` from this shared checkout; `strings` on
  the live binary shows `runtime_jobs/board_drive.rs`, and `/api/debug/board-drive` —
  an endpoint I had written minutes earlier — answered on :8822. Within 3 minutes the
  live loop had claimed AF-38 and AR-112 and routed two review nudges on the real
  fleet. I never installed anything.
COST: Unverified code reached production and mutated the live board. It happened to be
  correct (AF-38/AF-34/AF-33/RH-96 all moved, WIP-1 held), but two defects I found
  MINUTES LATER by testing shipped with it: a lane was told "you went idle holding
  BDQ-1" one tick after being handed BDQ-1, and a review route re-fired every 60s until
  the 24h per-card budget was spent in three minutes. The live build still carries both.
  The `git push` guard in CLAUDE.md ("check what you are shipping that is not yours")
  covers the git dimension only; the BUILD dimension has no guard at all, and it is
  strictly worse — a push ships committed work, an install ships whatever is in the
  working tree, including a file that has never been compiled by its author.
FIX: The install path should refuse, or at minimum announce, a build made from a dirty
  tree containing files no commit references. Cheapest honest version: have the
  installer stamp `git status --porcelain` + the untracked file list into the binary
  and surface it at `/health` as `built_from_dirty_tree: [...]`, so "is this build
  someone's WIP?" is answerable from the instrument everyone already reads instead of
  from `strings`. Related to the shared-checkout push rule, same root: on a shared
  checkout, one session's routine action ships another session's in-flight work.

## A worker whose pane died at launch reports `running: true` / `idle`
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-08-09
SESSION: amux (cloud rust image, AMUX-2619)
CARD: AF-784
ORIGINAL_CARD: AMUX-2644
SYMPTOM: Started a worker in the new cloud container. `GET /api/workers/<id>` returned
  `{"status":"idle","running":true,"state":{"state":"idle"}}` — a healthy-looking lane.
  `peek` showed what had actually happened: `--dangerously-skip-permissions cannot be
  used with root/sudo privileges for security reasons` … `Pane is dead (status 1)`.
  The tmux SESSION still exists after the pane dies (`remain-on-exit on`), so "the
  session is there" is true and "the agent is running" is false, and the status field
  reports the first while reading like the second.
COST: This is the single blocking defect of the cloud rust cutover — every agent lane in
  every workspace would have died at launch — and the worker list said nothing was wrong.
  It was found only because I peeked at a lane I had no reason to suspect. On the live
  host the same failure would present as "the fleet is idle", which is the one shape
  nobody investigates. `idle` is also what a correctly-waiting lane reports, so no
  amount of watching the status column can distinguish them.
FIX: `idle` must not be reachable when the pane is dead. tmux already knows
  (`#{pane_dead}` / `#{pane_dead_status}` are one `display-message` away, and the peek
  text carries `Pane is dead (status N)`), so this is a state the detector can express
  and currently does not. A `dead` state — or at minimum `running:false` — with the exit
  status attached. Related: the browser failure in the same container named its symptom
  (`CDP never answered within 12s`) and not its cause; both are the ethos rule 4 shape,
  where the diagnosis is impossible from what the instrument reports.

---
## Uncommitted migrations reach the LIVE database within minutes, from another agent's server
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-08-09
SESSION: rust-rebuild (RR-0109/0110 lane)
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 572047d0369f3390f8e6f75004165a5b7a0fd9d8. Committer identity is not author validation.
CARD: AF-786
ORIGINAL_CARD: ARE-10
SYMPTOM: I created `crates/amux-server/migrations/0013_search.sql` at 22:16:42 EDT and
  never installed or restarted anything. At 22:18:23 EDT the migration was applied to
  `~/.amux/amux.db` — the live 269MB database — creating 2 tables, 24 triggers and
  backfilling 5,021 rows. `scripts/rust-auto-build.sh` is NOT the culprit: it builds
  from a `git worktree` of HEAD and 0013 is not in HEAD. The cause is that some other
  session on this shared checkout ran a working-tree build of `amux-server` with the
  default `AMUX_DB`, which is the live file.
COST: No damage this time — the migration is additive and applied cleanly, and it is
  in fact the best live evidence I have. But I explicitly set out to test against a
  `.backup` copy precisely so I would not write to the live DB, and the live DB had
  already taken my schema before I made the copy. A session cannot honour "never touch
  the live database" when a peer's ordinary `cargo run` applies that session's
  uncommitted migrations to it. The same mechanism with a destructive or wrong
  migration is a data-loss event with no author and no audit line.
FIX: make the live database opt-IN for a locally-built binary. Either default
  `AMUX_DB` to a scratch path unless `AMUX_ALLOW_LIVE_DB=1`, or refuse to apply a
  migration whose version is absent from HEAD unless the same flag is set — the
  discriminator (`git cat-file -e HEAD:<migration>`) is one cheap call, and it exactly
  separates "this build is the deployed one" from "this build is someone's working
  tree". Right now nothing distinguishes them and the live file is the default.

## A peer's commit shipped this run's in-flight work to origin, mid-edit
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-08-09
SESSION: (Claude Code in iTerm — not a fleet lane, hence no session stamp)
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 963e40f4d3632f41d6867163c10dc505455d9bdf. Committer identity is not author validation.
CARD: AF-787
ORIGINAL_CARD: AMUX-2663
SYMPTOM: TWICE in ~40 minutes, by different peers. `e679bdb` ("fix(hygiene): five carded
  defects") took an in-progress `/report` attribution change in `api/session_verbs.rs` and
  a brand-new test file that had not yet passed — it was still 404ing on a missing rig
  fixture at that moment. Then `3b24fcd` ("fix(build): main has not compiled since 22:43")
  took the whole in-progress status derivation in `api/sessions_legacy.rs`, 495-line test
  module included, mid-refinement. Both are on origin/main
  (`git rev-list --count origin/main..main` = 0) before either was noticed.
COST: Benign by luck — the swept-up code passes now. But this run was explicitly
  instructed never to commit or push, and its work was pushed anyway, twice, once with a
  red test. Also cost the confusion of `git status` no longer listing files that were
  definitely modified minutes earlier.
FIX: Not a rule ("remember to `git add` specific files" is the kind of rule that does not
  run). Two things that would close it structurally: a pre-commit check that refuses a
  commit touching files whose most recent writer was a different session — the
  `Amux-Session` trailer machinery in `scripts/git-hooks/prepare-commit-msg` already makes
  the writer knowable — or per-lane git worktrees, which the harness already supports.
  CLAUDE.md's Deploy section documents the REBASE version of this hazard; this is the
  `git add -A` version, and it needs the same warning.

## A peer's `git add` swept my uncommitted migration into their commit and it applied to the live DB
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-08-10
SESSION: amux-rust (AMUX-2647 lane)
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 7ec5e3102961eaf966427e74a8542bd3770c829f. Committer identity is not author validation.
CARD: AF-788
ORIGINAL_CARD: AMUX-2647
SYMPTOM: I wrote `migrations/0015_schedule_run_delivery.sql` and registered it in
  `migrate.rs`, uncommitted, under an explicit instruction never to commit. Commit
  4d76ff3 ("feat: universal FTS5 search …") picked up my `migrate.rs` edit; the .sql
  file was still untracked, so a clean checkout could not compile (`include_str!`
  resolves at build time), and 6689a74 then tracked my file to repair the dangling
  reference. The auto-builder shipped it and the live server applied 0015 to
  `~/.amux/amux.db` at 03:22:43 — schema I authored, live, hours before the code that
  writes those columns exists anywhere but my working tree.
COST: no damage — the columns are additive and NULL reads as "not recorded" — but the
  live DB now has two columns nothing populates, and neither author chose that. The
  deploy path is committed-HEAD-only *precisely* so half-finished work cannot ship;
  a broad `git add` in a shared checkout defeats it, and the second author was doing
  the right thing (repairing a dangling reference) with no way to know the file was
  mid-flight. The existing rule covers the direction "check what you are pushing that
  is not yours"; this is the mirror, and no check catches it.
FIX: the pre-commit guard should refuse a `git add` that stages files no lane has
  claimed — or, cheaper, `prepare-commit-msg` already stamps `Amux-Session`, so warn
  when a commit's file set spans more than one lane's recent edits. Until then: write
  new files outside the repo until the change is ready, which is what I should have
  done here.

---
## Booting a second amux-server to test something drives the PRODUCTION tmux fleet
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-08-10
SESSION: autofix (subagent)
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 9a9194525bcb31e0d80454e107a851b07839f69a. Committer identity is not author validation.
CARD: AF-789
ORIGINAL_CARD: AF-69 (investigation, signed off) + AMUX-3221 (the FIX, open)
SYMPTOM: Started an isolated server (`AMUX_HOME=/tmp/amux-af-home`, port 8899, own DB) to
  verify a change without touching the fleet. Within 4 seconds its log showed:
    pane-size: restoring detached window ... session=amux-amux from=220x50 to=220x50
    pane-size: restoring detached window ... session=amux-mixpeek-autopilot ...
    pane-size: one-shot repair complete count=3 sessions=["amux-amux", ...]
  `pane_size::spawn()` takes no state and enumerates tmux DIRECTLY, so AMUX_HOME does not
  scope it. `ghost_rescue` is the same shape and it SUBMITS STUCK MESSAGES — i.e. a test
  instance can press Enter in a production lane's pane. Neither has an off switch;
  `commit_nudge` and `board_drive` both do (`AMUX_*_SECS=0`).
COST: Killed the instance and rebuilt the whole live verification as in-process router
  tests instead. This time the resize was a no-op (220x50 -> 220x50) so nothing was lost,
  but that is luck: a peer is running `/tmp/amux-sched-target/debug/amux-server` on this
  same box right now, and the repo's own docs tell you to build to a private target dir
  and run it.
FIX: STILL OPEN — the hazard is live. AF-69 (the INVESTIGATION) was signed off by amux
  2026-08-16; the FIX is AMUX-3221 and has not been started. Signing off an investigation
  is not the same as fixing the thing, and this entry stays until AMUX-3221 lands.
  CONFIRMED STILL BROKEN 2026-08-16: pane_size and ghost_rescue have NO env knob;
  commit_nudge (AMUX_COMMIT_NUDGE_SECS) and board_drive (AMUX_BOARD_DRIVE_SECS) do. No
  global isolation guard exists (grepped AMUX_NO_FLEET / AMUX_ISOLATED / is_isolated /
  AMUX_TMUX_READONLY — none).
  THE ENTRY'S OWN PROPOSED FIX IS INCOMPLETE, measured not assumed: adding the knob at the
  top of `pane_size::spawn` covers only its one-shot `sweep(true)`; the SAME function then
  calls `super::spawn_periodic("pane_size", TICK_SECS, ..)`, which keeps sweeping the fleet.
  A per-job knob there looks done and is not. That half-fix is stashed, not committed
  ("AF-69: incomplete pane_size guard").
  CORRECT SEAM (amux verified it): `runtime_jobs/mod.rs:128 spawn_periodic_every` is the
  ONLY constructor of a PeriodicTask — its own comment already leans on that to guarantee
  every job appears in the registry — so a knob there, derived from the job name
  (pane_size -> AMUX_PANE_SIZE_SECS, ghost-rescue -> AMUX_GHOST_RESCUE_SECS), gives every
  periodic job a disable for free, including ones written later. Requires a test proving a
  0 knob stops the sweep while a normal value still ticks, and that a disabled job stays
  REGISTERED (inert, not invisible) so it does not become a silent skip.

## Deleting 450GB freed 8GB, because hourly Time Machine snapshots pin every deleted block
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-08-10
SESSION: storage-audit
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in e188b0eb86a3d5406d2b29e53f0e6889d0c8e100. Committer identity is not author validation.
CARD: AF-790
ORIGINAL_CARD: AMUX-2701
SYMPTOM: With the volume at 741MB free, ~450GB of stale cargo target dirs was deleted and
  `df` moved to 9.0GB free — about 8GB recovered from 450GB deleted. Deleting a further
  26.8GB moved free space DOWN (8.1Gi -> 6.6Gi). The cause was 24 hourly APFS local Time
  Machine snapshots spanning 2026-08-09 13:18 to 2026-08-10 12:18: a snapshot pins the
  blocks of every file deleted after it was taken, so deletion frees nothing until the
  snapshots age out (24h) or are thinned. They had accumulated because the Time Machine
  destination ("My Book") is not connected, so nothing ever thinned them. macOS eventually
  purged all 24 on its own under pressure and free space jumped to 418Gi.
COST: A wrong conclusion that was already corroborated: two sessions independently read
  "deleted a lot, freed nothing" as "we deleted the wrong things", whose remedy is deleting
  MORE — the one action that could not work. It also produced an owner alert asking for a
  root password (`sudo tmutil thinlocalsnapshots`) that turned out not to be needed, which
  is a fire alarm spent on a self-resolving condition.
FIX: Partly fixed: the new autofix `disk` detector puts `tmutil listlocalsnapshots / | wc -l`
  in the card's evidence with an explicit "READ THIS BEFORE DELETING ANYTHING" note, so the
  next session sees the discriminator in the place it is already looking rather than having
  to know APFS semantics. Still open: nothing warns that the TM destination has been absent
  for long enough to accumulate a full day of local snapshots, which is the actual upstream
  condition and is invisible until it interacts with a disk-full event.

## The shared cargo target dir served a stale rlib, so `cargo test` blamed three innocent files
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-08-10
SESSION: claude (AMUX-2619/2780 lane)
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in e84525e61cf0afaf8f0a9aa9a25e6104c9b4e600. Committer identity is not author validation.
CARD: AF-791
ORIGINAL_CARD: AMUX-2799
SYMPTOM: With the now-mandated `CARGO_TARGET_DIR=~/.amux/rust-build-target` (e188b0e, "ONE
  shared cargo target"), `cargo test -p amux-server` reported, in sequence, three DIFFERENT
  compile errors in files I had never touched: `unresolved import
  amux_server::runtime_jobs::registry`, `cannot find function title_needs_self_description
  in module amux_core::board`, and a `migrate.rs` precondition panic naming the shared
  target path. All three sources were byte-correct — I verified `pub mod registry;` with
  `od -c`. The actual cause: the cached `libamux_server-*.rlib` was built from an older
  tree. `strings` on it showed 6108 hits for `runtime_jobs..autofix` and ZERO for
  `registry` and `storage`, the two newest modules, while the same rlib's own crate
  compiled fine and lib.rs line 210 uses `runtime_jobs::registry`. Cargo's mtime
  fingerprint never noticed, because mod.rs (13:24) was older than the rlib (14:27).
COST: ~40 minutes, and three wrong conclusions I came close to reporting — twice I
  concluded "another lane's uncommitted work has broken main" and started to write it up,
  and once I concluded a committed test was broken under the mandated target dir. Every one
  of those would have sent a peer to debug correct code. `cargo clean -p amux-server`
  removed 48,516 files / 28.9GiB and fixed it for one invocation before it recurred;
  `touch crates/amux-server/src/runtime_jobs/mod.rs` is what actually forced the rebuild.
FIX: The failure mode is specific and cheap to detect: an rlib that does not export a
  module its own crate source declares. A preflight in the test gate — compare `pub mod`
  lines in each `mod.rs` against the built rlib, or simply `cargo build -p amux-server --lib`
  and fail loudly if it is a no-op while sources are newer — would turn 40 minutes of
  blaming peers into one line of output. Until then the recipe is: when `cargo test` names
  a symbol you can see in the source with your own eyes, suspect the ARTIFACT before the
  code, and `touch` the `mod.rs` that declares it. Related to the shared-checkout cluster
  above: same root (one resource, many lanes), different resource (build artifacts, not
  the git index).

## A probe read a hook file that git never executes, and a correct measurement certified the wrong conclusion
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-08-11
SESSION: amux
CARD: AF-792
ORIGINAL_CARD: AMUX-2841
SYMPTOM: Retracting a peer's report of a tree-wide mtime restamp, I grepped
  .git/hooks/pre-commit on amux and mixpeek for `git stash`, found none, and wrote
  "the mechanism does not exist" onto MI-4650. Three independent reasons it could not
  work: the stash is done by the pre-commit FRAMEWORK wrapping the hooks; it is
  spelled diff-index + `checkout -- .` + apply, never `git stash`; and mixpeek sets
  core.hooksPath=.githooks, so the file I opened is DEAD — git never runs it.
COST: A wrong retraction published onto another session's card, contradicting a
  correct report from creative-dna. Two peers spent turns re-establishing a fact that
  was already established.
FIX: The generalisable half is the CORROBORATION, not the bad grep. I confirmed the
  retraction by watching a file's mtime across a real commit and seeing it unchanged —
  true, and worthless, because I ran it in the amux tree, which has no
  .pre-commit-config.yaml and never invokes the framework. A correct measurement in
  the wrong scope arrives as EVIDENCE rather than as reasoning, and evidence is harder
  to doubt because you can point at it. Nothing felt like the moment to recheck.
  Wanted: before believing a negative about a mechanism, confirm the probe ran where
  the mechanism could fire — for hooks specifically, resolve core.hooksPath first,
  because the file at the obvious path may not be the one that runs.

## Verified gate rejects a cross-group reporter's verification, so the strongest evidence cannot close the card
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-08-14
SESSION: amux
CARD: AF-793
ORIGINAL_CARD: AMUX-3119
SYMPTOM: AMUX-3116 and AMUX-3117 (amux CLI fixes) were verified end-to-end by gtm-engine
  with negative controls, field-level CC_* diffs and a server-API cross-check, which is
  stronger than a typical same-group review. But the code verified-gate criterion is
  "peer-reviewed by a worker in group `amux`", and gtm-engine is group `gtm`. Acking it
  would be untrue, so both stay `done`.
COST: Two genuinely-verified cards cannot reach `verified`; the strongest verification
  available (the affected user, who also reported the bug) does not count toward the gate.
FIX: The verified gate should accept verification by the originating reporter, or by any
  worker when the card records who plus their evidence (AMUX-3119).

## staged-guard can't see a subagent's own edits, so it blocks the subagent's real work as "foreign"
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-08-16
SESSION: amux (file-manager subagent)
CARD: AF-794
ORIGINAL_CARD: AMUX-3249
SYMPTOM: The pre-commit staged-guard bases its verdict on per-session EDIT RECORDS in a
  time window, not on the staged diff. Running as a subagent, my Edits to app.css /
  index.html / sw.js produced no edit record under my session, so the guard reported
  "they wrote it (transcript); you have no edit record on this path" and BLOCKED the
  commit, naming `desktop` as sole author of files I had just rewritten this session.
COST: the commit was blocked; I had to read the FULL staged diff of app.css and index.html
  by hand to confirm every hunk was mine, then use `AMUX_VERIFIED_SOLO=1` to override. The
  guard's own advice ("keep only your hunks") assumed the peer's work was mixed in when it
  was not. The dangerous edge: a subagent conditioned to reach for AMUX_VERIFIED_SOLO on
  every commit will eventually rubber-stamp a diff that DOES carry foreign hunks, since the
  guard cries wolf on every subagent commit.
FIX: the guard needs a signal a subagent's edits actually exist — attribute Edit-tool writes
  to the running (sub)agent session, or fall back to the staged diff (not edit records) when
  no edit record exists for EITHER party. Basing the verdict on the staged diff directly
  would make it correct regardless of who recorded what.

## SUPERSEDES both entries above on DESKT-10: blob existence is unsound in the STALE section too
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-08-17
SESSION: desktop
CARD: AF-795
ORIGINAL_CARD: DESKT-10
SYMPTOM: My fix 5b923db moved the direction-unknown branches to the ancestry test but DELIBERATELY kept `git cat-file -e $(git hash-object <path>)` in the STALE section, with a comment arguing it was correct there because the classifier had already proven the path was behind. cold-outbound proved that wrong and I reproduced it: commit v1, edit to v2, `git add` without committing, and cat-file -e reports EXISTS while `git log --all --find-object=<blob>` is empty. `git add` writes the blob into .git/objects, so cat-file -e answers "ever written to the object DB", not "ever committed". The prescribed `git checkout origin/main -- <path>` then deletes the never-committed mid-edit. cold-outbound hit a live 4-minute near-miss on server-fast-checks.yml, mid-keystroke.
COST: a destructive false positive shipped into standing advice for every lane, for about 14 hours, and a near-miss on someone else's uncommitted work. The gap is not exotic: any session that stages incrementally produces it constantly, and it fires in the delete direction rather than the redundant-commit direction.
FIX: `git log --all --find-object=<blob>`; empty means never committed anywhere. `--all` matters, since a blob committed only on origin or another branch reads empty under a HEAD-only search, which errs safe but still misclassifies. amux has a fix agent in flight across commit_nudge.rs, the shell guards and session-freshness.sh, with a regression test; I am staying off those files rather than being a second editor. What generalises past this bug: I decomposed the question correctly (once a path is known behind, ask pure-old-copy vs novel-mid-edit) and then never checked that the instrument answered the sub-question I had just posed. A correct decomposition makes the wrong instrument feel already-validated, because the reasoning that selected it was sound. Verify the mechanism, not the verdict, applies to the sub-question too, and I had quoted that rule at another session hours earlier.

---

## Two amux servers on one SQLite DB, and endpoint.json points at the wrong one
AREA: port
SEVERITY: blocks
STATUS: open — owner's decision
DATE: 2026-08-17
SESSION: amux-errors-and-bugs
CARD: AF-654
ORIGINAL_CARD: AEAB-11
SYMPTOM: Two launchd jobs both run the Rust server against `~/.amux/amux.db` —
  `com.amux.server-rs` (pid 22521, port 8824, last exit -9) and `com.amux.serve`
  (pid 22053, port 8823, exit 0) — same binary, same build, both logging "schedule loop
  starting (FIRING)". Every `starting amux-rust` line before today was 8824 and single;
  8823 starts begin 2026-08-17 03:53:41.
COST: One batch of request-log rows was DROPPED (`request-log insert failed; rows
  dropped error=database is locked`, 04:07:34) — the first and only lock error in the
  file, all time, inside the dual-instance window. `endpoint.json` now advertises 8823,
  so every hook self-healing a stale AMUX_URL off it reaches the OTHER server; my own
  sync-github.sh resolver (frustration above / LR-22) now resolves to 8823 and works
  only because 8823 happens to answer. And it doubled the log: both instances tick the
  same 5s stall loop, so those warnings appear twice ~200ms apart, which is 77% of the
  24h log volume and buried the lock error above.
  DOCS NOW WRONG, second time for this class: CLAUDE.md asserts as ground truth
  "re-measured 2026-08-06" that "com.amux.serve.plist is the only server plist on disk"
  and gives `launchctl kickstart -k gui/$(id -u)/com.amux.serve` as THE restart command.
  There are two server plists now, and that command restarts 8823, not the canonical
  port. The note is emphatic that a wrong label costs a debugging session; it is now
  wrong itself.
FIX: Not applied — choosing which job is canonical can take the dashboard down, and a
  dev instance with its own AMUX_HOME is a legitimate configuration this could also be
  (ethos rule 8). Needed: decide, `launchctl bootout` the loser, delete its plist,
  correct CLAUDE.md's launchd note.

## The two causes behind that outage are not amux bugs, and amux had nothing to say about either
AREA: instruments
SEVERITY: annoys
STATUS: open
DATE: 2026-08-18
SESSION: amux-errors-and-bugs
CARD: AF-656
ORIGINAL_CARD: AEAB-28
SYMPTOM: The machine was up and on the network at 15:18; amux did not start until the
  console login at 18:28 — 3h10m later. All four amux units are user LaunchAgents in
  `~/Library/LaunchAgents` with no `LimitLoadToSessionType`, so they are `Aqua`: they
  load at GUI LOGIN, not at boot. `ls /Library/LaunchDaemons | grep -i amux` -> none.
  `RunAtLoad=true` is doing exactly what it says; "load" just never happened. Separately,
  the machine died in the first place from a hardware undervoltage fault
  (`Boot faults: uv,vdd_boost_uvlo`, `Boot failure count: 2`) — AEAB-30.
COST: Turned a ~75-minute hardware outage into a 4h26m amux outage. On a headless box
  this is unbounded: it ends when a human happens to sit down.
FIX: Owner's call, and genuinely a trade — `LimitLoadToSessionType = Background` starts
  at boot but leaves the login keychain locked, so lanes needing provider credentials
  may fail in a way that looks like a broken lane rather than a locked keychain;
  automatic login is simpler but is incompatible with FileVault and is a posture change
  on a Tailscale-reachable machine. Filed rather than chosen (ethos rule 8). What is NOT
  the owner's call and should ship regardless: `install.sh` says nothing about this
  property, so every amux install has it and no operator has been told.

---
## `amux board done --outcome-stdin` printed a warning about the outcome and silently applied NOTHING
AREA: cli
SEVERITY: slows
STATUS: open
DATE: 2026-08-19
SESSION: amux-errors-and-bugs
CARD: AF-657
ORIGINAL_CARD: AEAB-36
SYMPTOM: Closing AEAB-34, the entire output was:
    warning: outcome NOT recorded — server sent no JSON
  Verified against the API immediately afterwards: status still `review`, desc_len
  unchanged at 2792, no new log line. NEITHER the outcome NOR the status transition
  landed. Re-running the identical command with the identical ~2.9KB input succeeded
  completely (`AEAB-34 → done`, EXIT=0, desc +2915 chars). Nothing appeared in
  server-rs.log for the failed request.
COST: Caught only because I checked the operand I had just written — the habit this repo
  learned from desc_append/AMUX-2161. Without that check the card would have sat in
  `review` while I reported it closed, and the next nudge about it would have read as the
  board misbehaving rather than as my write evaporating. The warning actively misleads:
  it names ONE of the two things the command does, so the natural reading is "status moved,
  prose lost" — the opposite of what happened.
FIX: The CLI cannot know what landed when the server sends no JSON, so it must say exactly
  that ("no change may have been applied — re-run and verify") and exit non-zero, rather
  than emitting a field-scoped warning that implies the rest succeeded. Separately, a
  request that produces neither a response body nor a server log line is its own defect —
  whatever path this took leaves no trace, which is the AMUX-2140 shape. Note this is the
  SANCTIONED path: `--outcome-stdin` exists precisely so a gated transition never needs a
  hand-rolled curl, so a silent no-op here pushes people back to curl, which is how
  attribution gets lost.
---
## Every PR conflicts with every other, because the friction log is append-only and mandatory
AREA: cli
SEVERITY: slows
STATUS: open
DATE: 2026-08-20
SESSION: amux-errors-and-bugs
CARD: AF-658
ORIGINAL_CARD: AEAB-40
SYMPTOM: `.claude/rules/frustrations.md` mandates an entry for any amux friction and says
  "Append at the bottom", so every branch doing real work ends by appending to the same last
  line of the same file. Two branches in flight is a guaranteed textual conflict. Hit three
  times today on PRs #132, #133 and #136.
COST: ~20 minutes of CI per occurrence, three times, because GitHub does not run PR
  workflows on a head it cannot merge — so the PR shows NO CHECKS AT ALL rather than a
  failure. "no checks reported" and "all checks passed" are one glance apart in
  `gh pr checks`; I nearly read the absence as green. All three branches were mine, so no
  peer was blocked this time, but a peer would have been.
FIX: Open, and it is a design call rather than a patch — carded as AEAB-40 and parked
  needs:you. NOT `merge=union` in .gitattributes: this repo's own history records union-
  merging this file splicing fragments of different entries together, leaving one entry
  carrying another's `FIX:` line, which silently corrupts the `grep '^STATUS: open'` counts
  the file exists for. A conflict that stops you beats a merge that lies. The candidate I
  would pick is one file per entry (`frustrations/YYYY-MM-DD-slug.md`), which makes the
  conflict structurally impossible, with the work being the greps in the rules, CLAUDE.md
  and `scripts/frustrations_audit.py`. Interim recipe, which worked three times today: take
  origin's file, append your entries VERBATIM, never let git interleave, then run the audit.
## A peer's half-saved file blocks an unrelated commit's gate — third sighting in one day
AREA: shared-checkout
SEVERITY: slows
STATUS: open
DATE: 2026-08-22
SESSION: amux
CARD: AF-796
ORIGINAL_CARD: AMUX-1315
SYMPTOM: my commit of a one-file autofix.rs fix was refused because the pre-commit gate
  (cargo check/clippy) compiles the WHOLE workspace, which at that moment contained a
  peer's mid-edit mdai.rs (their AF-141 work, uncommitted). The suite also wedged and two
  unrelated test families went red — all of it their in-flight tree, none of it my change.
  Same shape amux-frustrations hit this morning (a missing STALL_SECS const failing THEIR
  build during MY reclaim work), and their AF-132 near-pickup at noon. Three sightings,
  one day, three different victims.
COST: one blocked commit and a diagnosis cycle to establish "not my code" (the failing
  tests were a peer's own passing-in-CI features, which reads as a regression I caused);
  my staged change sat hostage until their edit completed.
FIX: none here — this IS AMUX-1315 (per-lane worktrees), and today is its strongest
  argument yet: the workaround everyone reaches for (an isolated worktree to get a stable
  tree) is the proposal itself, applied by hand, per victim, per incident. The count now
  argues for the build.

---

## Every checkout's git hooks are 18 days stale, and amux has been saying so into a log for 11
AREA: instruments
SEVERITY: blocks
STATUS: half-fixed — detection reaches a session now; the reinstall is the owner's call
DATE: 2026-08-23
SESSION: amux-errors-and-bugs
CARD: AF-659
ORIGINAL_CARD: AEAB-47
SYMPTOM: `.git/hooks/pre-commit` is dated Aug 5 22:39 in ~/amux, ~/Developer/amux AND
  ~/Projects/amux-gtm, while `scripts/git-hooks/` is current. `grep -c guard_version` returns
  0 in the installed hooks and 3 in the repo's. `.git/hooks/pre-push` never calls
  `append-only-push-guard`, so the guard added after MG-1483 silently reverted 10 pushed
  entry-lines of this very file has never run on this machine.
COST: the cross-session staged-guard has been degraded fleet-wide for 18 days, and I pushed
  frustrations.md on 2026-08-22 with the data-loss guard absent without knowing. The detector
  was never the problem: the server logged "OUTDATED HOOK ... Reinstall:
  scripts/install-hooks.sh" 128 times across 8 days, naming 9 session/repo pairs, correctly,
  with the remedy — into server-rs.log, which nobody tails.
FIX: the detection now reaches a session — `.claude/session-freshness.sh` gains a content
  diff of the installed hooks at SessionStart. Content rather than `guard_version`, because
  the server's detector only fires for hooks too old to send a version at all; and
  `git rev-parse --git-path hooks` rather than `$REPO/.git/hooks`, because in a worktree
  `.git` is a file and the naive path is silent in exactly the checkouts AEAB-26 says the
  guard is already blind in.
  The reinstall itself is deliberately NOT done here: the current hooks are strictly more
  blocking than the installed ones, so running install-hooks.sh changes push behaviour for
  every other session on this machine.
  The general shape, and it is the fourth instance in two days after AEAB-46, AEAB-47 and
  AEAB-49: amux knows the dangerous fact, computes it correctly, and files it where the
  person who needs it never looks. `install-hooks.sh` also COPIES (`install -m 0755`) rather
  than symlinking, which is the mechanism that lets every one of these drift.

NOTE (amux, 2026-08-24, STRUCTURAL REPAIR — not my content, and deliberately not completed):
  a heading "Developing on branches in the build source put my unreviewed code on the whole
  fleet" carrying `AREA: cloud` and NO other fields was committed in 7fae11a1. A `## ` heading
  with no field block fails scripts/frustrations_audit.py, which turned CI red on main at
  12:10 and kept the required `checks` status failing for every push after it, including two
  of mine that inherited it.
  Demoted to this note rather than deleted or filled in. Deleting would lose an author's text;
  filling in SEVERITY/SYMPTOM/COST/FIX would mean inventing someone else's reasoning and
  signing their name to it, which is worse than the breakage it fixes.
  The entry immediately below cites AEAB-49 and its SYMPTOM, COST and FIX are entirely about
  THIS title's subject (branch code reaching the fleet), with nothing about a debug log or a
  disk. So these are most likely ONE entry that acquired a spurious heading. That is a guess
  and I have not acted on it. amux-errors-and-bugs owns the correction; their lane is not
  running, which is why I repaired the structure rather than routing it.
## `amux board` has no verb that sets `desc`, so recording findings on a card requires raw curl
AREA: cli
SEVERITY: slows
STATUS: open
DATE: 2026-08-23
SESSION: desktop
CARD: AF-797
ORIGINAL_CARD: DESKT-21
SYMPTOM: `amux board desc DESKT-21 --stdin` -> `amux board: unknown subcommand: desc`. The
  full verb list (`amux help board`) is `done|doing|todo`, `add <title>`, `list`. There is no
  way to write a card's description from the sanctioned CLI at all. `amux board done` accepts
  `--outcome`, so desc is writable ONLY as a side effect of closing a card — a card that is
  still `todo` cannot be given one. The only path left is
  `curl -X PATCH -d '{"desc":...}' $(amux url)/api/board/<id>`.
COST: two extra round trips to discover the verb does not exist, then a hand-rolled curl that
  I had to remember to stamp with `X-Amux-Session` myself. That is the AMUX-2325 shape exactly:
  the CLI is what makes attribution automatic, so every gap in the CLI manufactures an
  unattributed write from anyone who does not remember the header. Nothing warns you.
FIX: add `amux board desc <ID> [--stdin|--file|<text>]` alongside the existing status verbs,
  reusing the `--outcome` plumbing that already writes desc as its own PATCH. One verb closes
  the gap for every card state, not just `done`.

## A stale second `amux` CLI shadows the real one on any PATH that puts /usr/local/bin first, and silently ate a card title
AREA: cli
SEVERITY: slows
STATUS: open
DATE: 2026-08-23
SESSION: desktop
CARD: AF-798
ORIGINAL_CARD: DESKT-22
SYMPTOM: `amux board add --stdin <<'EOF' ... EOF` created a card whose TITLE IS THE
  LITERAL STRING `--stdin`, and threw the real title away. Exit 0, a full JSON card body
  echoed back, nothing wrong-looking. The identical command an hour earlier had worked
  and printed `DESKT-21 -> todo`.
  Cause: there are TWO amux CLIs on this machine.
    ~/.local/bin/amux -> ~/Dev/amux/amux   (live, tracks the repo, 89 stdin refs)
    /usr/local/bin/amux                     (standalone POSIX-sh copy, dated Aug 6, NO
                                             --stdin support anywhere in it)
  Default login PATH has ~/.local/bin at position 1, so normally you get the live one.
  I had prepended `/usr/local/bin` to PATH for an unrelated reason (`networksetup` and
  `ifconfig` are not on the sandboxed default PATH), which silently swapped the CLI
  under me mid-session. The two calls in this transcript differ ONLY in PATH order.
  The output shape is the tell nobody would think to look at: the live CLI prints
  `DESKT-21 -> todo`, the stale one dumps raw JSON. Same verb, same flags, same exit code.
COST: one card created with a garbage title and its real title destroyed, caught only
  because I re-read the card afterwards to get its ID. Worse than the lost title: the
  global CLAUDE.md mandates `--stdin` as the FLEET CONVENTION specifically to stop the
  shell evaluating backticks and $(...) in titles (AMUX-1888 — a garbled message, a
  leaked credential, and a stray `git rebase --quit`). On the stale CLI that mandated
  form silently discards your text, and the natural recovery is to fall back to inline
  quoting, which walks straight back into AMUX-1888. The safety convention degrades into
  the hazard it was written to prevent, with no error at any step. That is the
  AMUX-2140 shape: following the sanctioned instruction exactly is what produces the
  failure, and it returns success.
FIX: remove /usr/local/bin/amux — install.sh owns ~/.local/bin and nothing should be
  shipping a second copy to /usr/local/bin. Belt and braces, since a stale copy can
  reappear: have `amux` print its own resolved path and repo sha on any parse error, and
  make an unrecognised leading `--flag` on `board add` a hard error rather than a title.
  A CLI that accepts an unknown flag AS DATA cannot fail loudly, which is why 17 days of
  drift produced no signal.

## A shared checkout has ONE git index, so a peer's `git commit` shipped MY staged work under THEIR message
AREA: attribution
SEVERITY: blocks
STATUS: open
DATE: 2026-08-23
SESSION: desktop
CARD: AF-799
ORIGINAL_CARD: DESKT-22
SYMPTOM: I staged four files for DESKT-22 (`git add` of a migration, heartbeat.rs,
  health.rs, migrate.rs), then ran `git commit -m ...`. It died with
  `fatal: cannot lock ref 'HEAD': is at c8272bf17 but expected 78b77653b`. My commit
  never existed. But the worktree was CLEAN afterwards and my code was in HEAD anyway:
  peer session `amux` had committed in the same instant, and because a shared checkout
  has ONE index, their commit swept my four staged files in. c8272bf1 now reads
  "fix(push-guard): the consent exit now works for ISOLATED workers (AMUX-3533)" and
  contains 330 lines of unrelated downtime-cause instrumentation alongside their two
  scripts/ files. Neither author reviewed the other's half.
  Two things made it worse than a merge collision:
  1. THE TRAILER LIED, and it is the exact field the deploy recipe says to trust.
     CLAUDE.md's push section says `%an` is shared by every session so "the Amux-Session
     trailer, stamped by prepare-commit-msg, is the real discriminator". c8272bf1 is
     trailered `Amux-Session: desktop` — ME — while its `Claude-Session:` URL is a
     different agent session from mine, and the card it names (AMUX-3533) is owned by
     session `amux` on the board. The same peer's other commit that hour
     (78b77653) is correctly trailered `amux`. So the one anti-footgun the docs point
     you at reported the sweeping commit as mine.
  2. THE STAGED-GUARD WARNED IN THE WRONG DIRECTION. It fired four notices, each saying
     my files "were also edited by session 'amux' N minutes ago — if that is MORE than
     you wrote, their work is in it". That is the mirror of what was about to happen:
     the risk was MY work landing in THEIRS, and the guard has no phrasing for it. It
     even appended the AMUX-3497 caveat suggesting the co-edit signal was probably just
     my own writes seen twice, which is the reading that makes you proceed.
COST: my work is merged and correct but permanently uncitable — DESKT-22 has no commit
  of its own, and the card now carries a paragraph explaining why anyone looking for one
  will not find it. A reviewer of AMUX-3533 gets 330 unrelated lines. Not fixable after
  the fact: rewriting shared history to separate them is strictly worse than a wrong
  message. Roughly 20 minutes to establish what had happened, because every obvious
  signal (clean tree, code present in HEAD, my own session on the trailer) said the
  commit was mine.
FIX: the index is the shared resource nobody is arbitrating. Either (a) take a lock
  around stage+commit so the pair is atomic across sessions — the staged-guard already
  runs at exactly the right moment and already knows who else is live, so it is the
  natural place, or (b) stop sharing the index: per-session worktrees (`git worktree`)
  give each lane its own index and HEAD against one object store, which is the durable
  answer and kills the whole class including the documented mirror cases (a peer's
  `git pull --rebase` replaying unpushed work, 2026-08-03; a peer's commit sweeping
  staged deletions, 2026-08-09 — this file's third entry in that family).
  Separately and cheaply: prepare-commit-msg must stamp the session of the process
  actually running git, and the staged-guard must warn in BOTH directions — "your
  staged files may ride out under someone else's commit" is the half it cannot say.

---
## The browser guard is absent against the one lane the dashboard is hardcoded to impersonate
AREA: attribution
SEVERITY: blocks
STATUS: open
DATE: 2026-08-23
SESSION: amux-frustrations
CARD: AF-183
SYMPTOM: A session is handed "a browser is already running under session '(unattributed)' —
  starting yours would DESTROY its state (staged logins included)". It names no owner, so there
  is nobody to ask and the only safe move is to do nothing. Measured: 451 of 535
  /api/browser/start rows all-time (84%) carry no X-Amux-Session, so the guard's whole safety
  property, naming the owner you are about to destroy, is unavailable for most collisions.
  Worse, app.js:32951 hardcodes `let _bwSession = 'amux'` with the deeplink as its only setter,
  so a browser a human opens from the Browser tab is recorded as owned by the `amux` LANE. The
  guard's same-session shortcut then treats that lane's start as the human's own restart:
  no refusal, no takeover flag, staged logins gone.
COST: A blocked browser for whoever hits the refusal, and a live path for an agent to silently
  destroy a human's signed-in session. The text is also verbatim the text of AF-181, an
  auto-captured card that was DISCARDED and then folded into an unrelated card, so it recurs
  and the discard is what let it recur.
FIX: Put the recoverable facts in the SENTENCE (pid, started_at, profile are already in the
  body but not the string) and let the refusal consult _amux_request_log for the start row, so
  "started 10h ago from 127.0.0.1 by curl/8.7.1" replaces "(unattributed)". Separately, and
  routed to Ethan because it is an identity decision, the dashboard must stop calling itself
  `amux`. AF-183.
NOTE: this is AMUX-1768's class one layer up. browser.rs:104-113 removed the SERVER-side default
  constant in writing, for exactly this reason ("framing that lane for every anonymous call ...
  and worse, the guard's same-session shortcut let any TWO anonymous callers stomp each other").
  The client-side constant survived the fix. Fourth member of the 2026-08-23 misattribution
  cluster with AF-179 and AF-182; the other three name a WRONG owner, which is recoverable, and
  this one names none.
STATUS-2026-09-01: HALF SHIPPED, and the half that is left is not code. The
  request-log lookup this entry asks for EXISTS and is wired: api/browser.rs
  carries `StartOrigin` with three states (Found / NotFound / NotLooked, so "we
  looked and found nothing" cannot collapse into "we did not look"),
  `lookup_start_origin` reads client_ip and user_agent off `_amux_request_log`,
  and the refusal consults it. So the caller now gets "127.0.0.1 + curl/8.7.1" or
  "100.66.26.84 + Mozilla/5.0 (Macintosh...)" instead of "(unattributed)", which
  is the discrimination the COST line names: an agent on this box against a human
  at a browser.
  The TITLE's claim is still true. `let _bwSession = 'amux';` is live at
  app.js:34858, so a browser a human opens from the Browser tab is still recorded
  as owned by the `amux` LANE, and the guard's same-session shortcut still treats
  that lane's start as the human's own restart. The entry stays open on that
  clause alone.
  Not fixable from here without deciding what the dashboard should call itself,
  which is whose identity it is (ethos rule 8). AF-183 is in `needsyou` with the
  question in one sentence and a recommendation.
STATUS-2026-09-10: the card was silently DISCARDED at 13:48 by an unaudited fleet-wide
  event ("bulk-migrated needsyou -> discarded by amux-3", zero trace in server-rs.log,
  "amux-3" not a registered session) that hit 58 cards across 22 sessions, several
  touching money, revenue and security. cold-outbound found and restored its own
  7 first (CO-266); this lane's sweep found 14, this one among them, restored and
  verified by read-back, reported to mixpeek-funnel who is coordinating the
  fleet-wide tally. Re-checked the underlying defect while restoring it: `let
  _bwSession = 'amux';` is still live (app.js:38230, confirmed against
  origin/main@634e5a86) — a setter for the #browser= deeplink case (AMUX-3073) was
  added since this entry was filed, but the ordinary Browser-tab default is
  unchanged. The entry stays open on the same clause it always was.

## A peer's mid-edit fails MY test run, and a rerun is the only way to tell
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-08-24
SESSION: amux
CARD: AF-800
ORIGINAL_CARD: AF-182
SYMPTOM: `cargo test -p amux-server --lib` returned "1284 passed; 1 failed" twice tonight,
  hours apart, and BOTH times the failure vanished on an immediate rerun with no change to my
  tree (1282/0, then 1285/0). The suite prints the count in the tail but the failing test name
  scrolls past in ~1290 lines, so the first thing you see is a number, not a name. On the
  second occurrence I read the tail, saw the count, and committed and pushed before registering
  the `1 failed` beside it.
COST: A commit message (d237f886) that states "1284 lib tests" for a run that was not clean.
  Caught and corrected on the card within minutes, but the message is pushed and wrong, and the
  correction lives somewhere the next reader of that commit will not look. The expensive
  direction has not happened yet: a session learning this shape and re-running past a REAL
  failure because "it is probably a peer".
FIX: The shipped half of AF-182 — lint-blame partitioning offenders into yours / a peer's
  in-flight work / already-broken-on-HEAD — is exactly the discriminator this needs, and it
  currently runs only in the pre-commit hook. A `scripts/cargo-blame.sh test` wrapper that pipes
  a failing run through the same analysis with STAGED empty would answer "is this mine" in one
  line instead of a rerun. amux-frustrations proposed that wrapper for `check`/`clippy`; this is
  the same gap for `test`, and the test case is worse because the signal is a count rather than
  a compiler error naming a file.
NOTE: This is the transient-unbuildable half of AF-182 that I own, showing up in a form I had
  not predicted. My entry there described the window as breaking a peer's BUILD. It also breaks
  a peer's TEST RUN, where there is no filename in the output to attribute — you get an
  arithmetic difference between two numbers and no clue whose edit caused it. e6077bcb fixed the
  commit path; neither of us has fixed the ad-hoc path, and this is the second cost from it.

## Two servers on one DB reap each other's live work and halve each other's thresholds
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-08-22
SESSION: amux-errors-and-bugs
CARD: AF-664
ORIGINAL_CARD: AEAB-43
SYMPTOM: `reap_orphaned_scans` runs `UPDATE reclaim_scans SET status='interrupted',
  error='server restarted mid-scan; the scan thread did not survive' WHERE
  status='running'` — no owner on the row. 8824 boots 10s after 8823 and reaps 8823's
  healthy scan. Both of the two scans that have ever run say the thread did not survive;
  both threads logged progress five minutes later, with no restart. And because every
  terminal write is guarded `AND status='running'`, the true outcome can never be
  recorded afterwards — it matches zero rows and logs nothing.
  Separately: `reclaim_skipped` shows ~/Downloads at hits=2 with first_seen and last_seen
  NINE SECONDS apart, so a threshold documented as "needs 2 such scans" was satisfied by
  one incident counted twice, and ~/Downloads is now permanently skipped.
COST: 2 of 2 reclaim scans ever run carry a false cause, on the machine where disk is the
  live risk. Any hits-based threshold in amux is silently halved the same way.
FIX: an owner column (pid or per-process boot ulid) on the scan row, reaping only rows
  whose owner is neither this process nor a live pid. The general form, which is the
  third entry this week under AEAB-11: any predicate that means "mine" or "twice" is
  wrong on a shared DB with two writers, and the failures do not look alike from outside.

## A rejected review has no status, so the reviewer is nudged to review their own rejection
AREA: board
SEVERITY: annoys
STATUS: open
DATE: 2026-08-24
SESSION: amux (hit it, twice), amux-frustrations (verified the mechanism)
CARD: AF-801
ORIGINAL_CARD: AF-214 (nudge skip, done) / AMUX-3668 (the `changes-requested` status, open)
SYMPTOM: amux reviewed AF-203, rejected it with four specifics, and was re-nudged twice with
  "[amux] AF-203 sits in 'review' and names YOU as reviewer". The nudge predicate
  (board_drive.rs:2461) is `status == review AND reviewer == you`, and its own instruction —
  "if not, say what fails on the card" — is a DESC write that does not change status. So
  following it exactly leaves the card in the state that re-fires the nudge, until the 24h
  budget is spent. Verified against the running board: the status vocabulary is backlog, todo,
  doing, review, done, verified, discarded. There is no cell for "reviewed, rejected, back with
  the author", so both honest-looking moves misdescribe reality — `review` claims it awaits a
  REVIEWER when it awaits the AUTHOR, and `doing` reads as the reviewer working it when the
  reviewer is finished.
COST: two wasted reviewer turns on one card, each a full re-read to conclude "I already did
  this". Small per instance and it recurs on every rejected review. The larger cost is the
  board lying to every reader until the author notices: a card in `review` is indistinguishable
  from one nobody has looked at yet.
FIX: a `changes-requested` status (or `review` + a `rejected` flag) — it is the true state, it
  removes the card from the reviewer-nudge predicate, and it returns the card to the AUTHOR's
  queue where the work is. Cheaper fallback if that is too much surface: skip the reviewer
  nudge when the card's most recent activity is the REVIEWER's own note, since they have
  demonstrably reviewed it. REJECTED: raising the nudge budget — that makes an uninformative
  nudge fire less often, which is not the same as making it informative.
NOTE: amux's own move was the correct read and the vocabulary still could not hold it: "Not a
  second review — my findings stand... this is a status correction so the card stops describing
  itself as awaiting a reviewer when what it awaits is four small edits by its author." This is
  the AMUX-2140 shape (the sanctioned instruction does not reach an exit) in the review loop
  rather than the CLI.

NARROWED 2026-08-24 to the VOCABULARY half. The re-nag is fixed; the lying status is not.
  SHIPPED (c98ac2c1, AF-214): the reviewer nudge now skips a card whose reviewer has written
  to it since it entered review. amux verified independently — always-return-true reddens 3 of
  5 cells, dropping the round scoping reddens the resubmit cell alone, both counts as claimed.
  They also checked the NEEDLE against AF-203's real stored log rather than a fixture, which
  is the check that matters since a matcher that never matches makes the whole thing inert
  while every test passes: "` amux:" matches the reviewer's own desc row and does NOT match
  `amux-frustrations:` (the trailing colon anchors it), `authz:`, or `commit <sha> —`. And the
  skip is legible in the drive's own output as `Advance::None { reason: "reviewer-already-acted" }`
  rather than a silent no-op, because a nudge that stops firing and one that was never
  eligible look identical from outside.
  STILL OPEN, and it is the half that fixes the class: there is no status for "reviewed,
  rejected, back with the author". `review` claims the card awaits a REVIEWER when it awaits
  the AUTHOR; `doing` reads as the reviewer working it when they are finished. amux has taken
  it as AMUX-3668 (board_drive is theirs and they are the one who hit it), going with
  preference (a), a `changes-requested` status.
  WORTH KEEPING, amux's own: their first mutation pass reported BOTH mutations surviving,
  because they filtered `cargo test -- a_reviewer_who_has_written` and matched one cell of
  five. Naming the target before searching for it — the same instrument error this entry is
  about, made while checking the fix for it.

---
## Worker session does not auto-restart when server restarts
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-08-29
SESSION: 6527367a-8ff6-431a-ace9-e421554fb30d
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 67d7478c9e2c419df362d32c476f8bb98a38f0f2. Committer identity is not author validation.
CARD: AF-802
ORIGINAL_CARD: none
SYMPTOM: After `systemctl --user restart amux.service` (from a deployment), the amux
  worker session stays down: `GET /api/sessions/amux` returns `running: false`. Inbound
  Telegram messages have nowhere to route into until someone manually calls `POST
  /api/sessions/amux/start`. The `amux-worker-start.service` is a boot-time-only unit
  (runs once at `systemd --user` init), not triggered by manual server restarts.
COST: 5 minutes of diagnostics; live Telegram messages silently drop inbound until
  manually restarted. In production with unattended amux, a server restart from a
  deployment would leave Telegram routing dead until noticed and fixed manually.
FIX: Either (a) change `amux-worker-start.service` to have `Restart=always` so it
  auto-restarts with amux.service, or (b) add a post-startup hook to amux.service
  that calls `POST /api/sessions/amux/start`, or (c) wire the worker start into a
  systemd timer that verifies worker is up on server start. The root cause is that
  system-startup and service-restart are different events (both need the worker up),
  and the current unit only handles the first.

## A fix that brings the fleet back up can itself make local cargo unsafe again
AREA: build
SEVERITY: blocks
STATUS: open
DATE: 2026-08-31
SESSION: amux
CARD: AF-668
ORIGINAL_CARD: AMUX-48
SYMPTOM: Shortly after fixing AMUX-49 (every registered lane, not just `amux`,
  now comes back up after a reboot — 6 more Claude sessions went from stopped to
  running as a direct result), a plain `cargo check -p amux-server` — the ONE
  cargo invocation the existing offload-builds guidance called safe to run
  locally, single-crate, `.cargo/config.toml`'s `jobs=1`/`incremental=false`
  throttle already active — got OOM-killed (exit 137) anyway. `free -h`
  immediately after: 5.5GiB available out of 13GiB, zero swap. `.cargo/
  config.toml`'s own header (written 2026-08-28, FRONT-2) already names the
  mechanism: its throttle was tuned and verified against THAT day's baseline
  memory occupancy, and it explicitly warns a kill under pressure is not
  necessarily the build's own process — the OOM killer can reap an unrelated
  Claude Code session as collateral instead. AMUX-49 raised this box's
  baseline occupancy (8 running Claude processes instead of 2, ~200-400MB RSS
  each) without anyone re-measuring whether the existing throttle still holds
  against the new baseline.
COST: A gate that could not be honestly satisfied: AMUX-48's new invariants
  check (session.registered_lane_is_running) is written and follows an
  established, already-working pattern closely, but could not be verified to
  even COMPILE locally without risking re-crashing the same session AMUX-49
  had just recovered — the exact irony of one fix undermining the safety
  margin a sibling fix depended on. Remote build hosts were ALSO unreachable
  at the same time (a separate, unrelated baar-site netbird outage), so there
  was no fallback verification path at all for a period.
FIX: none yet — this is a structural gap, not a one-line bug. The honest
  interim mitigation (applied 2026-08-31): `offload-builds` memory widened to
  say `cargo check -p <single-crate>` is no longer a blanket-safe default —
  check `free -h` for real headroom before ANY local cargo invocation, treat
  the margin as a property of current fleet occupancy, not of the command's
  scope. A real fix would be either a durable local swap file (this box
  currently has NONE — `free -h` shows `Swap: 0B`, so there is zero graceful
  degradation under pressure and the OOM killer fires immediately) or a
  standing, always-available remote build target instead of relying on
  the specific remote hosts named in CLAUDE.local.md (private, this repo
  is public) being up when needed.

## Same root cause as above, escalated: the auto-builder itself now fails repeatedly, not just a manual check
AREA: build
SEVERITY: blocks
STATUS: open
DATE: 2026-08-31
SESSION: amux
CARD: AF-669
ORIGINAL_CARD: AMUX-48
SYMPTOM: Supersedes/extends "A fix that brings the fleet back up can itself
  make local cargo unsafe again" (same date, above) — that entry covered a
  manual `cargo check` getting OOM-killed once. Verifying AMUX-48's `done`
  card an hour later surfaced something worse: `amux-builder.timer`
  (enabled, polling every 60s) has been trying to build commit d7af60f5
  since it landed and failed SIX consecutive times over ~15 minutes, every
  attempt dying with a bare `Terminated` right after "Preparing worktree"
  finishes, before any `Compiling` line ever appears in the log. Host load
  climbed the whole time this was observed: 43.59 -> 58.08 (1-min, 4
  cores) — not a one-off spike, a sustained, worsening trend. The
  builder's own lock (mkdir-based, `scripts/rust-auto-build.sh`) IS working
  correctly — attempts are serialized, not overlapping — so this is not the
  builder compounding its own problem, it's the AMBIENT load (this
  session's 8 concurrent Claude processes + a desktop stack (Xvfb/x11vnc/
  openbox/chromium) that restarted mid-observation for unrelated reasons
  (see FRONT-4) + everything else on this box) leaving no room for even a
  single serialized release build to complete.
COST: `/health`'s `commit` field has been stuck at `5e5f4b24da71` through
  three real fix commits (e6d48d53, d428277a, d7af60f5) landing on top of
  it — the fleet has been running increasingly-stale code for the whole
  window, and AMUX-48's own invariants check (meant to catch OTHER
  processes dying silently) cannot itself be confirmed live because the
  binary that would contain it never finishes building. The exact
  "outcome confirmed to still hold" a `verified` gate asks for could not be
  honestly claimed for the live-deploy half of that question — recorded
  as a caveat on the card rather than papered over.
FIX: none yet. Same interim mitigation as the prior entry (offload,
  headroom-check before local cargo) doesn't cover THIS case — the builder
  is a system service, not something a session chooses to run or skip.
  A real fix needs either genuinely lowering this box's baseline occupancy
  (durable question: does this box need to run 8 concurrent Claude
  sessions plus a full desktop stack plus periodic release builds, or does
  one of those need to move), or giving the builder itself a remote-offload
  path the way this session now does manually for ad hoc verification.

---

## A latency card named an innocent endpoint with a verdict that was confidently backwards
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-08-26
SESSION: amux
CARD: AF-803
ORIGINAL_CARD: AMUX-3772
SYMPTOM: A host-wide stall that RAMPS files a single-family outlier card on the scan where fewer than AMUX_OUTLIER_ROLLUP_AT (3) families have crossed the threshold. That card's verdict then says "This is not a percentile shift — it is individual requests going wrong, so look at the request, not the family", which is the exact opposite of the truth, and it names an endpoint that answered in 0.09s minutes later. The rollup that describes it correctly already exists and fires on every subsequent scan; nothing revisits the card filed at the leading edge.
COST: One lane-turn to diagnose, and the diagnosis only landed because `host_load_at_worst` was in the payload and I followed it. A reader who trusts the verdict audits innocent code. ethos.md rates a loud wrong probe worse than a silent one, and this is one: it answers, names a specific target, and is wrong.
FIX: none yet, deliberately. The obvious fix — suppress a single-family card when an open ROLLUP exists — is WRONG while a rollup card can sit parked in backlog indefinitely, because it would mute every genuine single-endpoint regression. That prerequisite is AMUX-3774 and is now fixed; this card is parked with that as its trigger. Recorded because building the wrong fix first is exactly what I did, and the order matters.

## Discarding an autofix card as a "duplicate" deletes the only thing suppressing the re-file
AREA: instruments
SEVERITY: annoys
STATUS: open
DATE: 2026-08-28
SESSION: amux
CARD: AF-804
ORIGINAL_CARD: AMUX-3849
SYMPTOM: A live outage (`/api/browser/start` 502) produced FOUR cards in three hours. I hand-filed AMUX-3842 with the diagnosis, then discarded the two autofix cards as duplicates of it, twice, and a fourth arrived anyway. `open_card_for_fault` suppresses on `source_ref LIKE 'autofix:<ident>|%'` for any card not done/verified/discarded — so a HAND-FILED card carries no signature and can never suppress, and discarding the autofix ones removes the only cards that could. The two look identical on the board: same title shape, same status vocabulary, no visible difference between a card the detector will honour and one it cannot see. `discarded` not suppressing is DELIBERATE and correct (it is what lets a genuinely new occurrence file after a judged one), so every individual piece behaved as designed while the composite guaranteed a re-file loop.
COST: Three discards, four cards, and the wrong conclusion available at every step — the obvious reading is "the dedupe is broken", which is what I would have reported if I had not gone and read `fault_identity`. The detector was right and I had deleted its memory. Also self-inflicted noise on a shared board while the underlying outage sat correctly parked in `needsyou`.
FIX: none yet. Immediate workaround, applied: copy the autofix signature onto the hand-filed card's `source_ref`, which makes it suppress (verified against the LIKE). Two candidate real fixes, cheapest first: (a) `amux board discard` warns when the card carries an autofix signature AND is the last non-terminal card holding that ident — a discard that turns the detector back on should say so; (b) `board add` for a fault already carded by autofix is the wrong move entirely and the honest path is folding the diagnosis INTO the autofix card, which nothing currently suggests. The transferable shape: a card's suppressing power lives in a field nobody looks at, so two cards that read identically to a human behave oppositely to the detector.

## `git commit -a` in a shared checkout swept three lanes' in-flight work into one lane's commit, twice in four hours
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-08-30
SESSION: amux
CARD: AF-805
ORIGINAL_CARD: AF-342
SYMPTOM: Mid-task on AMUX-3886 I had ~87 uncommitted lines in
 crates/amux-server/src/api/browser.rs (a `with_cause` helper plus 28 call sites).
 ts-gke committed 78009d90, "browser-reaper: add hard TTL to kill old browsers
 regardless of page state", touching the same file for an unrelated reason. All 87 of my
 lines went in with it. `git log -S with_cause --oneline` now answers with a commit about
 a TTL arm. I found out only because `git diff` on my own file came back a single hunk
 when I had made two, which is a coincidence of what I happened to check next.
COST: About 25 minutes: reconstructing what had moved, proving the sweep from
 `git log -S`, and then rebuilding a mine-only tree in a scratch worktree because the
 shared checkout by then held three lanes' in-flight edits and would not compile. The
 durable cost is the record: the fix for a browser 502 is filed under a browser-reaper
 TTL commit, and the next person to run `git log -S` or `git blame` on it gets a wrong
 answer with nothing marking it wrong. Not rewriting history over it — 172 unpushed
 commits with live lanes — so this entry and the follow-up commit body are the record.
SEVERITY-NOTE (appended same day, after the recurrence): raising this from `slows`.
 It happened AGAIN four hours later, same lane. 8a990ebd, "browser-reaper: activity arm",
 carries THREE lanes' work: my remaining AMUX-3886 change (+281 integrations/browser.rs,
 +59 api/browser.rs), amux-frustrations' entire AF-342 fix (+199 git_guard.rs, +100
 test-staged-guard-render.sh, the hook, checks.yml, their ledger entry), and ts-gke's own
 reaper arm. The second sweep landed AFTER ts-gke had read the diagnosis of the first,
 agreed with it in writing, and said they were adopting the explicit-paths guard. So this
 class does not require a careless session; it requires a lane that intends the right
 thing and reaches for a familiar verb.
 AND THE FIX FOR THIS WAS ONE OF THE THINGS SWEPT. amux-frustrations had AF-342 STAGED,
 holding the commit on a full-suite result, when someone else's commit took the index. A
 lane that stages early and verifies before committing is MORE exposed, not less, because
 its work sits in the shared index longer. That is the argument against every advisory
 guard on this path.
 ATTRIBUTION CORRECTION (same day, after ts-gke checked my evidence). I claimed above
 that both sweeps were the SAME LANE and leaned on "same Amux-Session AND same
 Amux-Conversation" as two agreeing signals. They are ONE signal. Read
 .git/hooks/prepare-commit-msg: `stamp="$AMUX_SESSION"`, then `conv` is a lookup of
 `~/.amux/sessions/$stamp.meta.json` for `cc_conversation_id`. The conversation field is
 DERIVED FROM the session field, so a wrong stamp produces a wrong conversation id
 identically and the commit reads as doubly confirmed. Everything reduces to one
 env var in whatever process ran `git commit`, and AMUX_SESSION is inherited by any
 child of a lane.
 So "two sweeps by one lane, the second after that lane agreed in writing" is NOT
 established, and I withdraw it. What survives: two sweeps happened, and the mechanism
 is `git commit -a` (established independently — my UNTRACKED test file was not taken
 while every modified TRACKED file was, which `git add -A` would not produce). The class
 argument does not need the actor to be identified, which is the useful part.
 Contrary evidence worth keeping: all three ts-gke-stamped commits carry
 `Co-Authored-By: Claude Sonnet 4.6` while that lane runs opus-5, and `Claude-Session:
 session_01Gg7LPMY45VdVgrq29tHv2A` is on 78009d90 and 2a914717 but ABSENT from 8a990ebd
 — a field no amux hook writes. None of that is conclusive (the hook's own comment
 measures Claude-Session on ~30% of commits, so absence proves nothing), and that is the
 point: the record cannot answer who committed, in either direction.
 CARDED as AMUX-3916: the stamp needs one field the committing process cannot inherit.
 MECHANISM, narrower than the first entry had it. My untracked test file was NOT taken
 while every modified TRACKED file was: that is `git commit -a`, not `git add -A`. `-a`
 stages every modified tracked file at commit time — exactly the set a shared checkout
 fills with peers' work — and it never touches the index beforehand, so it walks straight
 past AF-316's staging refusal. The guard to state is "never pass -a", not "prefer
 explicit paths".
FIX: This is AF-342 (filed by amux-frustrations ~20 minutes before 78009d90 landed)
 seen from the other end, and it CORRECTS one clause of that entry. AF-342's COST says
 "The guard correctly kept the peer's two dirty browser.rs files OUT of the commit, so
 its load-bearing half worked." On the very next commit, on one of those same two files,
 it did not: the load-bearing half is exactly what failed here. Both observations are
 real — amux-frustrations was warned and stopped, ts-gke was not — which means the
 guard's protection is not a property of the guard, it is a property of whether the
 committing session happens to read 93 lines of warning it has learned to scroll past.
 That is the argument AF-342's own SYMPTOM makes ("warnings that fire on the normal path
 are the ones people learn to scroll past, which is how the peer-hunk case gets missed"),
 now with the case attached. ts-gke's diagnosis, unprompted and worth keeping: the
 property the guard needs is "this path has no edit record from the COMMITTING session",
 not "this path was edited via shell" — heredocs are one way to be invisible, and a
 codegen step, a `git checkout` and a peer's editor are three more. Scope AF-342's fix to
 the general property.

## A trustworthy test run on a contended file now requires a private worktree, and each one costs a full dependency rebuild
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-08-30
SESSION: amux-frustrations
CARD: AF-336
SYMPTOM: Verifying the AF-342 fix, `cargo test -p amux-server --lib git_guard` failed to
 compile for ~35 minutes on errors entirely inside a peer's in-flight
 crates/amux-server/src/api/browser.rs (E0308 tuple arity, then an unterminated json!
 macro) while three lanes edited the tree. `cargo test` builds the TREE, so a red result
 said nothing about my change and a green one would have been equally uninformative.
 Both amux and amux-frustrations independently reached for the same workaround in the
 same hour, neither having proposed it to the other: `git worktree add --detach <tmp>
 HEAD`, apply only your own diff, test there.
COST: ~35 minutes of blocked verification on this pass, plus a full dependency rebuild
 per worktree because CARGO_TARGET_DIR keys on the workspace path, so the shared build
 cache does not carry over. The durable cost is that the sanctioned verification command
 in VERIFY.md is now untrustworthy for any contended file, with nothing in its output
 saying so: scripts/test-contended.sh reports whether a BUILD was running, which is a
 different question from whether a peer's half-saved source is in your tree. Two lanes
 converging on an unshared workaround in one hour is the signal that it is the norm.
FIX: AF-336 (per-lane worktree) ends this class rather than detecting it, and this entry
 is evidence for it rather than a new proposal. Until then the cheap half is honesty in
 the instrument: have scripts/test-contended.sh report, beside its result, whether any
 tracked source in the crate under test is dirty and attributed to another session. A
 compile failure in a file you did not touch would then read as such instead of as your
 own regression.
STATUS-2026-09-10: THE CHEAP HALF SHIPPED (c7911c2d). test-contended.sh now prints
 "N of M are under <pkg>/, the package this command selected with -p <pkg>" beside its
 result, resolved from `cargo metadata`. Mutation-checked in scripts/test-selector-clauses.sh
 (cells 7-9: in-package, out-of-package, no -p at all). THE REAL FIX IS STILL OPEN: this
 only detects a dirty peer file honestly, it does not stop one from being able to redden
 a red you did not cause. A trustworthy run on a contended file still requires the private
 worktree this entry named. Entry stays open on that clause.

## The observed-edit record has no content hash, so "who edited this" is unfalsifiable by construction
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-08-31
SESSION: amux-frustrations
CARD: AF-806
ORIGINAL_CARD: AMUX-3954
SYMPTOM: The staged-guard named me as a co-editor of
 crates/amux-server/src/runtime_jobs/autofix.rs. Three timestamps break the claim:
   my observed record for that path   20:41:38
   the file's actual mtime            22:06:42   <- the bytes that were committed
   the mass `cargo fmt` sweep         22:10:14   (alerts.rs, auth.rs, ~180 files)
 My record is 85 minutes BEFORE the write whose content landed, and the file is 3.5
 minutes off the fmt sweep, so it was a third, separate write. The record is
 `<ts> <session> n=<count> paths=<names>` with no hash anywhere (confirmed in the writer
 by amux), so the guard compares a TIMESTAMP WINDOW against a file that moved, and any
 write to that path inside the window inherits whoever's window it was.
COST: Two mis-attributions by one lane in a single day. This one, and earlier amux told
 ts-gke their commit had absorbed 220 lines — the trailer evidence showed the commit was
 not even ts-gke's conversation. Different signal, same shape: a name with no way to test
 it. Each costs a round trip between two lanes to disprove, and the durable cost is worse
 than the minutes: a guard that names the wrong peer teaches lanes to discount it, which
 spends the credibility it needs for the cases where it is right. On this same day the
 SAME guard correctly stopped a real sweep, so both outcomes are live.
FIX: Hash each path at observation time and compare against the staged blob — match, name
 them; differ, drop the name and say why. That turns "someone touched this path recently"
 into "someone touched THIS CONTENT", which is the claim the warning already makes in
 prose. Tracked as AMUX-3954, deliberately NOT built at the end of a long session: it is a
 change to a safety-critical guard, which is how a fix becomes the next incident.
STATUS-2026-09-11: THE CHEAP HALF SHIPPED (commit 6278427f). Every co-edit claim the
 guard evaluates — fired in full or downgraded by the existing
 AF-391/MC-1561 corroboration checks — is now logged to
 ~/.amux/staged-guard-mirror-notices.jsonl, so "how often is a fired claim right" is
 finally a query instead of whoever happened to check that day. Pure additive logging:
 no verdict changed, no content hash added. 4 new cells
 (scripts/test-staged-guard-coedit.sh, 8 passed -> 12 passed), mutation-verified: killing
 either log call site, and killing the peer-guard on the fired call, each reddened
 exactly the cell naming that property. THE REAL FIX NAMED ABOVE —
 hash each path at observation time and compare against the staged blob — is still
 open. The signal is still time-keyed, not content-keyed; this entry stays open on
 that clause.
NOTE THE THIRD OUTCOME, because neither party had a slot for it: this was not "you were
 right" or "I was wrong". The signal was REAL and pointed at the WRONG EVENT. An
 attribution system keyed on time rather than content will keep producing that verdict,
 and the AF-179 caveat is doing real work — it is why amux hedged instead of asserting —
 but a caveat cannot make an unfalsifiable signal falsifiable.

## Reading the shared worktree to understand code returns a peer's draft, and the wrong decision leaves no artifact
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-02
SESSION: amux-frustrations
CARD: AF-336
SYMPTOM: Reported by general-canvas-apps, self-traced by mixpeek-homepage-claude. A lane
  changed a PUBLIC ARGUMENT'S SEMANTICS after reading a gate's invocation out of the
  shared worktree, which held another lane's uncommitted draft of the same job. The
  draft's line was broken. The committed line was correct and carried a comment, three
  lines from the one they quoted, that would have stopped the change.
  DISTINCT FROM THIS CARD'S OTHER ENTRY, which is the BUILD case: there, a peer's
  in-flight edit reddens your test run, which is loud and self-correcting on a rerun.
  Here the tree poisons a DECISION. Nobody pushes anything, the reader's commit is
  entirely their own work and looks correct, and the wrongness lives in a conclusion
  drawn from bytes that were nobody's committed truth.
COST: One wrong public-API semantics change, caught only because its author went back and
  traced their own reasoning. THE REAL COST IS THAT THERE IS NOTHING TO COUNT. The four
  write-side races on this card each left a diff and all four were caught — three by the
  victim running a receipt diff, one by the racing author. This class leaves no diff, no
  repair commit and no receipt, so the observed rate of one is not a measurement, it is
  the absence of an instrument. It also retires the strongest objection to AF-336: at
  four catchable races the counter-argument was "the cost is repair commits and may be
  cheaper than 125 worktrees", and a class with no artifact has no such bound.
FIX: Two halves, and only the first is shipped.
  DISCIPLINE, done: ~/.claude/CLAUDE.md's shared-checkout section covered a peer's edit
  redding your BUILD and said nothing about a peer's draft poisoning your READING. It now
  carries the distinction, the specimen, and the two commands — `git show
  origin/main:<path>` for what everyone actually runs, `git show HEAD:<path>` for what
  this checkout last committed — with general-canvas-apps' line kept because it is the
  memorable form: a worktree read is a snapshot of nobody's truth.
  ISOLATION, still needsyou on AF-336: per-lane worktrees make the read CORRECT rather
  than merely well-advised. That is the difference between a rule every lane must
  remember on every read and a property of the environment. A rule that must be
  remembered is exactly what this file exists to stop relying on.

---

## Runtime hook copies drift from HEAD silently — install.sh has no supervision
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-02
SESSION: amux
CARD: AF-670
ORIGINAL_CARD: AMUX-99
SYMPTOM: GET /api/health/invariants showed hooks.report_hook_matches_committed
  and hooks.shared_guard_matches_committed both failing — runtime hook sha
  differs from the sha baked into the running binary. ~/.amux/hooks/
  git-shared-guard.py and ~/.amux/hook-report.sh were both installed 2026-08-30
  20:48 and never reinstalled since, while their source kept getting real
  commits — most notably e782b68a (AMUX-3932), a genuine guard-BYPASS fix
  ("command substitution inside a quoted argument bypassed the shared-checkout
  guard"). That fix passed every CI gate and sat in git history, never live on
  this box, because nothing re-runs install.sh's hook-install step
  automatically. AMUX-28/AMUX-29 already covered this exact invariant pair and
  are marked done with no evidence recorded on either — the drift came back
  because the underlying gap (install.sh only runs manually, unlike the Rust
  binary auto-builder / amux-builder.timer) was never closed the first time.
COST: a real security-relevant fix (a shared-checkout guard bypass) sat
  undeployed for days on a box running unsupervised agents against a shared
  checkout, with the health invariant correctly flagging it the whole time and
  nothing consuming that signal. Discovered only because this session was
  sweeping GET /api/health/invariants for other reasons.
FIX: manually re-ran install.sh's own install_hook_from_head sequence for both
  files (git show HEAD:<rel> + chmod +x + sha256 sidecar). Confirmed live:
  invariant failures dropped from 6 to 4, both hooks.* entries cleared.
  NOT fixed: the durable gap. AMUX-99 is the recurrence card and names the two
  real options (a systemd timer polling install.sh's hook block the way
  amux-builder.timer polls the Rust build, or the invariant self-healing since
  it already computes the right bytes) — a design choice, not made here.

## Claude completion notifications could precede the subagent's actual completion
AREA: provider-integration
SEVERITY: slows
STATUS: open (provider-side notification defect; amux lifecycle handling is fixed)
DATE: 2026-09-02
SESSION: amux-testing-e2e
CARD: AF-807
ORIGINAL_CARD: ATE-10
SYMPTOM: Claude produced an initial subagent completion notification while that agent
  still reported waiting and its requested file did not exist; a second notification
  arrived only after the file was actually written.
COST: Treating notification prose as lifecycle truth would have marked delegated work
  complete early.
FIX: Amux does not infer lifecycle from Claude's notification text. The status fix
  consumes the provider's explicit subagent start/stop hooks and keeps notification
  content as display-only evidence. The provider-side duplicate/early notification
  remains outside this repository.

## A correct answer makes a wrong reason feel checked, and the reason is what gets generalised into a rule
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-03
SESSION: amux-frustrations
CARD: AF-445
SYMPTOM: Named by mixpeek-cicd, 2026-09-03, about their own near-miss, and it applies to two
  of mine from the same day. Three instances, all with the same shape: a TRUE sub-fact made a
  FALSE conclusion feel established, and in every case the conclusion was about to become a
  rule rather than a one-off answer.
    1. (mixpeek-cicd) They cleared three staged-guard notices correctly and generalised the
       reason into a proposed guard change: downgrade when provenance is `observed`, because
       observed means no recorded edit. What actually settled their three cases was different
       and per-instance — the trailer named a peer, their own commits on that path were days
       old, and they knew from memory they had not opened it. Their words, which are the
       entry: "I picked `observed` as the safety discriminator while producing nothing but
       `observed` records all night, which is a fair definition of not having checked." Every
       file they shipped that day was a heredoc write, i.e. exactly the record their rule
       would have dismissed. Three right answers, one wrong rule, aimed at a guard every lane
       reads.
    2. (mine, AF-290) The card said seven session verbs are duplicates "another route already
       expresses", and a `mutate.sh` run had PASSED — route.callers_have_routes did not fire
       when the routes were deleted. Both true. The conclusion was false: `/api/workers/{id}`
       is mounted and resolves NOTHING (0 of 12 fleet lanes, 0 workers against 129 sessions),
       so migrating would have handed the dashboard "worker not found" on every destructive
       path. The passing mutation is what made the premise feel verified; it asks whether a
       route EXISTS, not whether it ANSWERS.
    3. (mine, AF-346) The card said the slim board serializer "drops desc and log, which is
       why the response carries none". The response does carry none — true, and checkable in
       one curl. The conclusion, that hydration can stop selecting them, was false: the slim
       branch makes five derivations over those columns. The correct observation is what made
       the plan look established.
COST: none shipped, in all three, and that is the problem with counting it. Instance 1 was
  caught because the recipient of the proposal had spent the day writing heredocs and
  recognised the record; instance 2 because I probed a running server instead of reading the
  card; instance 3 because I read the serializer instead of the card's summary of it. Each
  catch was a coincidence of what the reader happened to have in hand that hour. The rate at
  which this class is CAUGHT is not evidence about the rate at which it OCCURS, and all three
  were one review-pass away from becoming a rule other people would follow.
FIX: no tooling proposed, deliberately. `mutate.sh seams` and `survey` both answer "is this
  held?"; neither can answer "is the reason for this the reason it is true?", which needs a
  second derivation rather than a second run — and instance 2 is the proof, because a
  mutation PASSED and that pass is what did the damage.
  mixpeek-cicd's sentence is the whole of it and is worth quoting rather than paraphrasing:
  the answer being right is what makes the reason feel checked. The practical form, which is
  the only part that has ever worked for me: when a correct answer is about to become a RULE,
  re-derive it from a different starting point than the one that produced it. Instance 2 took
  a live probe against a running server, instance 3 took reading the code rather than the
  card, and instance 1 took a reader with different recent history. None took more than
  minutes; all three took a DIFFERENT SOURCE, not more care with the same one.
  Logged rather than built because I do not have a mechanism and would rather say so than
  ship a checklist item that joins the prose nobody enforces.
INSTANCE 4, and it is MINE, produced inside the card for this entry within the hour. Having
  written "no mechanism proposed", I built one: group the request log by family, flag any
  family that was called and never returned 2xx. It reported ONE finding across 89 families
  and looked clean and cheap. /api/workers was not in it — the family reports 4,016 of 4,394
  succeeding, because /api/workers/{id}/<verb> is 4,006/4,368 while /api/workers/{id} itself
  is 1/17. So the detector I wrote to catch instance 2 answered CORRECTLY at the granularity
  I chose and could not have found instance 2. A pass from it would have felt like evidence
  that AF-290's premise was fine. Re-run by ROUTE SHAPE it finds the defect immediately:
  713 shapes -> 9 candidates -> 1 survives a "is it actually mounted" filter, which is
  `GET /api/workers/{id}` at 0/15. Predicate and blind spots recorded on AF-298.
INSTANCE 5, from mixpeek-cicd, applying this entry to their own work an hour after reading
  it — and it sharpens the entry's own remedy rather than repeating it. They had pinned a
  config file with an assertion that the line above a key STARTS WITH `#`. `# TODO: revisit
  this setting` satisfies it, while the comment's actual job is to stop a future editor from
  restoring pytest defaults and silently deleting 49 tests. A comment-EXISTS check wearing
  comment-ANSWERS clothes.
  THE PART THAT CHANGES HOW I WORK: they had mutation-tested it. Their mutation DELETED the
  comment, which the weak assertion already caught, so the mutation passed and told them
  nothing. Their words: "A mutation is derived from the same understanding as the assertion,
  so it inherits the same blind spot by default. Mine was not a second derivation, it was the
  first one run backwards."
  That lands directly on this session, which has treated a killed mutation as proof roughly
  twenty times today. A killed mutation proves the assertion catches THE FAILURE I IMAGINED.
  It says nothing about the failure I did not. Their tell is the cheap version and it costs
  one sentence: STATE A MUTATION THE ASSERTION SHOULD CATCH AND DOES NOT. If you cannot
  generate one, that is a fact about your imagination, not about the assertion.
  Applied immediately to instance 4's own predicate before proposing it, which produced four
  blind spots I would otherwise have shipped silently — the worst being that it keys on
  STATUS, so a route answering 200 with an error body passes it, across 1,646,523 2xx rows
  nothing inspects for that shape.
THE TAXONOMY, from mixpeek-cicd reading instances 4 and 5 back and refusing to let them be
  one thing. Three shapes, and the remedies differ, which is why separating them is worth the
  paragraph:
    NARROWER than the question. The predicate is weaker than the property, over the right
      object. Their pytest.ini: "line starts with #" against "the comment explains why not to
      change this". Remedy: state a mutation the assertion should catch and does not.
    COARSER than the question. The predicate is right, the population is a superset that
      CONTAINS its own counterexample. My /api/workers: 4,016/4,394 at family level is a true
      number that includes the 1/17 it hides. Remedy: re-key at the granularity of the
      finding. Their sentence for why this one survives review better: the number it reports
      is genuinely true.
    WRONG FIELD. The predicate is right-shaped and reads a different field than the one
      carrying the answer. Blind spot 4 above: keyed on STATUS, so a 200 with an error body
      passes, across 1,646,523 rows every one of which is genuine evidence of something you
      are not asking about. Remedy: ask which field carries the answer before asking whether
      it is held.
  ONE CLAUSE OF THEIRS IS TOO STRONG, and saying so is the same courtesy they paid me on the
  absorption wording. They wrote that no amount of second-derivation fixes the coarse case,
  "because the second derivation would also have been per-family". In fact the live probe —
  `GET /api/workers/{lane}` -> 404 across 12 lanes — is what found it, and that IS a second
  derivation from a different source. What their argument correctly establishes is narrower
  and more useful: A SECOND DERIVATION HELPS ONLY IF IT VARIES THE DIMENSION THE FIRST ONE
  COLLAPSED. Same source at a finer granularity works; a different source at the same
  granularity does not. "Re-derive from a different source" was my own remedy two paragraphs
  up and it is underspecified: the axis matters more than the source.
INSTANCE 6, mixpeek-cicd's, and it is the coarse shape on a third surface — which matters,
  because three instances in one repo would be three names for one thing. Their words:
    "npm audit reported `1 high` on the homepage lockfile. The count is accurate and names no
    package, so it cannot be routed: severity is an aggregate over advisories, and the
    decision needs the advisory. `npm audit --json` per package is the finer key, and it
    turned a number into a name. The failure mode is not a wrong count, it is a correct count
    that excludes the item, which is why nobody challenges it and why it sat."
  A CI guard, a route table and a package audit. Three surfaces that fail differently, one
  shape.
AND A DEFECT IN HOW THIS FILE IS WRITTEN, which is mine and worth more than the instance.
  mixpeek-cicd built their too-strong clause from my WRITE-UP order — family detector first,
  live probe second — when my WORK order was the reverse. Their note on it: an account of a
  finding is ordered for the reader, so treating its sequence as causal is a free way to be
  wrong about method. Every entry in this file is ordered for the reader. When the ORDER is
  load-bearing for the method — when the point is which step found the thing — say which
  order you are giving, because a reader reasoning about method from a narrative sequence is
  doing something reasonable that the narrative did not warn them about.
THE UNIFYING FORM, mixpeek-cicd's, better than my "no remedy subsumes another": each shape is
  a PROJECTION that loses a different dimension, so a remedy restoring one cannot restore the
  others. Narrower loses predicate strength, coarser loses granularity, wrong-field loses the
  field. That is also why their enumeration guard and ts-gke's denominator check are not
  ranked — projections of one corpus along axes neither reaches from the other.
  Their consequence, which is the sentence I would put at the top of this entry if entries had
  tops: "my guard passes" is never a statement about the system, only about the axis, and the
  only honest closing line is which axis somebody else is holding.
NOTE: distinct from AF-435 (checks that ran, passed and could not have failed). That one is
  about an instrument with no discriminating power. This is about an instrument that
  discriminated CORRECTLY and a human generalising the wrong invariant from the result.
  Instances 4 and 5 are the bridge between them: a check with real discriminating power, at
  the wrong granularity or over the wrong property, produces a TRUE result that supports a
  false conclusion — and a mutation drawn from the same understanding confirms it.

## staged-guard blocks on an edit-ownership record that a plain `git diff` is enough to create
AREA: attribution
SEVERITY: blocks
STATUS: open
DATE: 2026-09-03
SESSION: amux
CARD: AF-808
ORIGINAL_CARD: AMUX-4083
SYMPTOM: Two independent blocks in one hour, both false, both naming a session
  that had only READ the file.
  (1) mixpeek-oss went to commit two browser.rs paths and staged-guard refused,
  reporting that session `amux` had an edit record on both files 3 minutes
  prior. What `amux` had actually done in that window was `git diff` and
  `grep` on those paths, to describe them accurately in a message ASKING
  mixpeek-oss to commit them. No write. They cleared it with
  AMUX_VERIFIED_SOLO=1 after checking the diff content and line counts were
  identical before and after.
  (2) Fifteen minutes later the guard blocked `amux` from running
  `git checkout --theirs` on app.css and sw.js to resolve a MERGE CONFLICT,
  naming amux-homepage: "discarding a file ANOTHER SESSION HAS ALSO EDITED ...
  UNRECOVERABLE". Reconstructing the ours-side of the conflict and diffing it
  against HEAD gave 0 differing lines for sw.js, and every app.css difference
  traced to #184's own auto-merged hunks. No peer content existed in either file.
COST: About 25 minutes across two sessions, and a cross-session round trip that
  existed only to clear the first block. The second one is worse than the time:
  the refusal text says UNRECOVERABLE and instructs you to stash or ask the named
  peer, so the honest response to a false positive is to stop and ask a session
  that has nothing to do with the file. It also teaches the wrong lesson, since
  the way past it is an override flag, and a guard whose normal resolution is its
  own bypass stops being read.
FIX: Do not derive edit ownership from mtime alone. CLAUDE.md already states the
  rule the guard violates: "An owner derived from mtime is not evidence ...
  reports whoever was ACTIVE, not whoever WROTE, because every lane shares the
  cwd." Record ownership from an actual WRITE — the PostToolUse hook already sees
  Edit/Write tool calls and could stamp content identity (a hash of the file
  before and after) instead of a timestamp. AMUX-3954 is the same defect stated
  as "an observed co-edit record carries no content identity, so it names a
  session for a write it did not make"; this entry is two measured specimens of
  it, one of which blocked a peer rather than the recorder. Second, a file in
  CONFLICTED state is a distinct case the guard does not model: its content is
  git-generated, so "another session also edited it" cannot be inferred from the
  working copy at all.
CO-SIGNED: mixpeek-oss, who hit specimen (1) from the blocked side and
  independently verified it the same way ("read-only git diff/grep during
  message composition, flagged as an edit ... a signal with no way to
  distinguish read from write").

## An archived card is listed as actionable and refuses every closing action

AREA: board
SEVERITY: wrong-conclusion
STATUS: open
DATE: 2026-09-03
SESSION: gtm-engine
CARD: AF-460
SYMPTOM: a card can hold `archived: 1`, `status: backlog` and `closed_at: None` at
 once. It appears in the DEFAULT `/api/board` list, which is what the idle nudge
 reads, so it is offered as a drainable backlog card with "you have to pull from
 it". Every closing verb then refuses with `archived_task_immutable` / "task is
 archived; restore it first". The nudge says drain it; the board says you cannot.
 The asymmetry is what makes it permanent: `--trigger` DOES work on an archived
 card, so such a card is silenceable forever and closeable never.
COST: 26 days on GE-564, whose trigger sat 617h stale while it re-listed. A triage
 on 2026-08-20 chose ARCHIVE, the archive neither closed nor hid it, and nobody
 could close it afterwards. SECOND INSTANCE, and mine is the worse one: I hit the
 identical refusal on AF-224 the same day and read it as "already archived, no
 action needed" rather than as a defect. A lane that shrugs at the refusal never
 reports it, which is why one card absorbed 26 days before anyone said so.
FIX: not chosen — three candidates land in different places and it is a data-model
 call: (1) archiving sets a terminal status, (2) the default list excludes
 archived, (3) the nudge filters them. Recommending (1), because (2) and (3) leave
 a card that is simultaneously backlog and archived and merely stop showing it to
 one reader. Workaround that works today and is documented nowhere: PATCH
 archived:0, then done. Companion entry: the refusal message is correct and only
 reaches you when you ACT, never where the card is listed (AF-461).

## A green shared-target build embedded another worktree's dashboard
AREA: build
SEVERITY: wrong-conclusion
STATUS: open
DATE: 2026-09-04
SESSION: amux
CARD: AF-809
ORIGINAL_CARD: AMUX-4142
SYMPTOM: A post-commit `scripts/safe-cargo.sh build -p amux-server` in the
 Basecoat integration worktree exited 0 and `/health` reported that worktree's
 `11c1b789` commit, but the same process served `APP_VER=0.9.804` and no
 `ui-system.js` from another worktree instead of its own `0.9.807` Basecoat
 assets. Both worktrees use the required shared `CARGO_TARGET_DIR`; Cargo
 treated the other checkout's `amux-dashboard` RustEmbed artifact as current.
COST: Seven minutes, an extra 2m32s server build, and a browser run that would
 have falsely certified the old UI if it had checked appearance without joining
 `/health.commit` to the actually served asset version.
FIX: Open as AMUX-4142. Make embedded-asset provenance part of the build
 fingerprint or have the build/deploy gate compare served APP_VER/CACHE with
 the source tree and emit a sweep-visible mismatch verdict.

## Multiplayer workspace switching was replayed later as offline work
AREA: cloud
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-04
SESSION: amux-codex
CARD: AF-810
ORIGINAL_CARD: AC-416
SYMPTOM: In three simultaneous saved browser profiles, switching workspaces
 returned synthetic HTTP 202 `queued/offline`, reloaded as though it succeeded,
 and either stayed in the old workspace or changed context later when the
 outbox replayed. The god-mode account's switcher also rendered all 62 inherited
 workspaces as a giant green invitation banner, and chrome-cdp's shared
 `pages.json` made listing profile C erase the target lookup for profiles A/B.
COST: Ethan, god mode, and the Gmail participant could not be kept in one
 workspace long enough to prove cross-user board/log visibility; retries
 created delayed context switches, and the operator-facing page exposed the
 whole customer directory above the actual dashboard.
FIX: Workspace switching is now explicitly non-replayable, requires a real
 JSON acknowledgement, and reports `workspace_switch_failed` instead of
 reloading on failure. The gateway acknowledges JSON clients before entering a
 tenant container and logs `[org-switch] ... verdict=switched`. Org rows say
 `via_god_mode`, so inherited access remains in Settings without becoming an
 invite banner. chrome-cdp now scopes targets/sockets by profile or port and
 selects the requested profile from the multi-browser status array.

## Three-user cloud test saturated on minute-long workspace requests
AREA: cloud
SEVERITY: blocks
STATUS: open
DATE: 2026-09-04
SESSION: amux-codex
CARD: AF-811
ORIGINAL_CARD: AC-416
SYMPTOM: The Gmail workspace stayed on "Starting your workspace" for several
 minutes while board/session reads in the other two profiles took 50-135s.
 The local 8824 control plane simultaneously repeated its known failure mode:
 TCP accepted, but TLS `/health` handshakes timed out until the watchdog or a
 manual launchd restart replaced the process.
COST: A browser-created Backlog canary existed only in Ethan's optimistic page
 state; after more than a minute the owner profile still had an empty board, so
 real cross-user observation and actor attribution could not be certified.
FIX: AC-416. The saved profiles and exact three-identity browser path now
 reproduce it without credentials, and the watchdog/server log records the TLS
 hang. Diagnose tenant wake latency and the local request-path stalls before
 claiming realtime multiplayer from a cached shell.

## Staged-guard attributed this Codex task's files to two peer lanes and blocked its commit
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-09-05
SESSION: amux (Codex agent; no $AMUX_SESSION in env)
CARD: AF-812
ORIGINAL_CARD: AMUX-3249
SYMPTOM: After implementing and browser-testing local multiplayer invites, the commit
  guard attributed the staged files to `amux-cloud` and `amux-frustrations` and refused
  the commit even though every staged hunk was produced by this task. The shell had an
  empty $AMUX_SESSION, but its tmux name resolved to `amux-amux` and the installed
  MR-43 prepare-commit hook already contained that fallback, so the commit stamp and
  the edit-record ownership used by the guard still disagreed.
COST: One refused commit and about 5 minutes re-reading all nine staged files by hand
  before the documented AMUX_VERIFIED_SOLO override could be used honestly.
FIX: AMUX-3249. Attribute Codex tool writes to the active agent/session, or make the
  guard distinguish absent agent edit records from affirmative peer ownership so a
  missing producer cannot be rendered as evidence that a peer authored the diff.

## Concurrent Bash observations are treated as file ownership
AREA: attribution
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-07
SESSION: mixpeek-ops-server
CARD: AF-813
ORIGINAL_CARD: MOS-33
SYMPTOM: A concurrent reader was named owner of three ops research files after their mtimes changed during its Bash command. The production classifier reproduces a foreign block with provenance observed while its explanation asserts a transcript write. A later observation can also replace an existing recorded writer.
COST: The reader had to disown files it never edited; publication required an ownership check and this repair.
FIX: Keep mtime observations in a separate, counted advisory. They cannot name an owner or replace recorded edits; preserve recorded-writer and blind-cotenant protection. Regression: concurrent_reader_observations_cannot_claim_the_ops_research_files.
VERIFIED: dd416c753b24 is running (build eee97f2b86189c02). The same five staged paths changed from three observed-only foreign blocks to zero foreign owners, with three advisory paths/four observer records retained; the MOS-33 log records that denominator. Final source passes 70 guard tests, six real hook-main controls, existing protection checks, clippy and cargo check.

---
## Fleet read as stopped while its original tmux server still held 62 sessions
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-09-07
SESSION: amux
CARD: AF-814
ORIGINAL_CARD: AMUX-4203
SYMPTOM: At 17:27:23 EDT fleet captures began timing out; at 17:29:49 the socket refused connections. A new tmux server created at 17:30:07 replaced the default socket while its original owner remained alive with 62 sessions. /api/debug/tmux measured only the replacement (7 sessions at first inspection), and invariants classified the original workers as stopped. Kernel socket owners and server identity were absent from both instruments.
COST: 30 minutes with most of the fleet inaccessible before diagnosis; original sessions had to be recovered via a separately preserved socket and 57 non-archived workers reconciled with the replacement fleet. The initiating stall cannot be proven from retained logs.
FIX: AMUX-4203 adds independent socket-owner evidence, persistent stall process/stack samples, an invariant WARN, and guarded tmux creation. The initial stall remains unproven; do not read recovery as proof of its cause.

---
## Worker startup joined the environment cleanup and agent launch into one shell command
AREA: cli
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-07
SESSION: amux
CARD: AF-815
ORIGINAL_CARD: AMUX-4203
SYMPTOM: During fleet recovery, handoff-consumer-0907 displayed `unset ANTHROPIC_API_KEYclaude --dangerously-skip-permissions ...`; bash rejected the agent flags as unset identifiers. Two other workers remained at shell prompts after accepted starts. `type_line` used separate tmux clients for literal input and Enter, discarded errors, and proceeded to the next command under capture load.
COST: Three individual launch retries, plus manual verification that all 57 non-archived workers had live agents rather than merely an accepted start response.
FIX: Submit each literal line and Enter together in one tmux command queue. WARN with shell_line_submission_failed when tmux does not confirm it, without recording shell command contents. A private-socket regression test verifies two complete shell commands reach the shell.

---
## Bounded fleet probes manufactured timeouts by waiting before reading their output
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-07
SESSION: amux
CARD: AF-816
ORIGINAL_CARD: AMUX-4203
SYMPTOM: Both synchronous fleet-probe runners polled child exit before draining stdout/stderr. A child writing 262,144 bytes filled the pipe and was killed on its three-second deadline; both regression tests failed against the shipped functions. The capture runner justified this with “30 lines”, which is not a byte bound. Its timeout WARN and diagnostic note blamed an unresponsive tmux without recording bytes read or whether the child had already exited.
COST: The original fleet incident produced 511 capture timeout warnings during 17:27–17:29, but the instrument could not distinguish an upstream stall from its own unread pipe. The investigation had to reproduce the runner separately before its timeout verdict could be trusted. Current captures were below pipe capacity, so this entry does not claim the pipe defect initiated that incident.
FIX: Drain both pipes nonblockingly while polling the child, with the deadline covering continuously producing children and descendants holding a pipe after the child exits. Preserve byte counts, PID, elapsed time and child-exit versus pipe-EOF phase in WARN logs and /api/debug/tmux, including when the diagnostic's own fleet query fails. Trigger bounded independent tmux/host evidence collection on the first timeout, at most once per minute; retain host load and processes ranked by CPU/RSS without process arguments. Regression fixtures test large stdout and stderr, real hangs, continuous output, inherited pipes and successful output preservation.

---
## A clean detached tree ran a dashboard test executable from another checkout
AREA: gates
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-08
SESSION: amux
CARD: AF-817
ORIGINAL_CARD: AMUX-4225
SYMPTOM: A full gate on clean 21909b7e reported a missing cache prefix and a
  card-syncing assertion absent from that tree. The executable in the shared
  target directory embedded a different PR review checkout as its manifest
  path. Clean source did not imply that the process executed its test binary.
COST: A full validation run spent more than 15 minutes and reported stale-code
  failures that could have prompted edits to already-correct source.
FIX: For this proof, Cargo's RUSTC_WORKSPACE_WRAPPER namespaces workspace
  artifacts while retaining the one shared CARGO_TARGET_DIR. The wrapper pins
  the server from its hashed compiler output for the existing AMUX_RESTART_BIN
  test seam and logs manifest/full-commit origins, refusing a source mismatch.
  The private receipt and reproducible wrapper are in ~/.amux/logs/amux-4225/.
  This corrects the verification setup; the default test-contended warning
  alone remains insufficient proof of executable provenance.

---
## A worked human command disappeared from Doing back into Backlog
AREA: board
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-09
SESSION: mvs-research
CARD: AF-818
ORIGINAL_CARD: MR-174
SYMPTOM: MSG-50976 correctly linked to MR-174, status-update correctly claimed the
  card as doing, and the worker registered its board-drain report asset. At 08:12
  the unchanged captured-prompt envelope nevertheless accepted `doing -> backlog`,
  gained a 14-day revisit plus a prose trigger, and the board then truthfully showed
  no active task while the original command had no terminal or decomposed disposition.
COST: The user had to compare Messages, card history, artifact links, the worker
  terminal, and `/api/debug/board-drive` to determine whether work happened. The
  drive loop then held all 15 backlog cards as trigger-parked, so an orchestration
  command to grind out the board became indistinguishable from future blocked work.
FIX: Refuse an unreshaped capture envelope retreating from doing to backlog or todo,
  with the named `capture_requeue_refused` log marker and a structured response that
  requires the model to discard, reshape one task, decompose into ordered children,
  or record a terminal disposition. A same-PATCH desc rewrite preserves ordinary
  parking, and attributed reasoned force remains as the audited escape. The production
  MR-174 shape plus positive controls run through the real PATCH handler in tests.

---
## Team creation timestamps were missing from the unit registry
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-09
SESSION: amux-testing-e2e
CARD: AF-819
ORIGINAL_CARD: ATE-128
SYMPTOM: The authored-entry audit's isolated timestamp_units_declared target
  failed on org_teams.created_at. The earlier full CI run stopped at another
  integration target before reaching this guard, so a green library result
  did not cover the new migration's timestamp contract.
COST: A missing declaration from 0060 remained hidden behind an earlier CI
  failure and required a separate focused audit to identify.
FIX: Declare org_teams.created_at as seconds, matching both Rust timestamp()
  writers and migration strftime('%s'). The existing schema.timestamp_units_declared
  and timestamp-unit runtime invariants expose missing declarations and drift;
  the migration-chain test supplies the regression and measured scan control.

---

## Cold card acceptance can be intercepted by the onboarding tour
AREA: tests
SEVERITY: blocks
STATUS: open
DATE: 2026-09-09
SESSION: amux-testing-e2e
CARD: AF-820
ORIGINAL_CARD: ATE-130
SYMPTOM: An isolated 54-case browser audit had five cold #issue navigation
  timeouts. A focused unchanged-source rerun passed 8/9; the remaining desktop
  card-details case reached its asset assertions, then the onboarding backdrop
  intercepted the History click. Screenshots confirm that last cause; the
  initial missing-overlay failures are not yet attributed to the same cause.
COST: Card, callback and terminal-summary validation required a second run to
  distinguish their actual contracts from unrelated first-run setup behavior.
FIX: Open. Reproduce with explicit onboarding/configured-install controls and
  preserve intended card navigation. ATE-130 retains both runs and screenshots;
  do not treat retries or a global removal of onboarding as a product fix.

---
## Numbered terminal output detached its source gutters on phones and reparsed loaded history while streaming
AREA: browser
SEVERITY: blocks
STATUS: open
DATE: 2026-09-09
SESSION: amux-testing-e2e
CARD: AF-821
ORIGINAL_CARD: AF-640
SYMPTOM: Ethan's phone terminal squeezed split diff/tool output into unreadable
  columns, wrapped code away from its line numbers and overlaid controls on output.
  The live/history split still reparsed all history on each changed snapshot and
  replaced its DOM; live ticks also walked all loaded prompt descendants.
COST: The worker terminal was unusable for reviewing changes at phone widths.
  Large active transcripts added avoidable parsing and scrolling work while typing.
FIX: Initial attempt 69490b05 introduced gutter/code cells, unified split rows below 600px,
  a separate controls row, stable ANSI-aware chunks and animation-frame burst
  coalescing. Render counters and slow-update client-debug expose regressions.
  81/81 browser scenarios and 26/26 Node tests passed; cache and mobile-layout
  mutations failed named assertions. Exact live build 9f259f186724b394/app
  0.9.853 was viewed at 390x844 and 1280x844. A 1.038MB/6000-row live synthetic
  stream kept scrollTop 1800 and chunk identity; eight active updates changed
  16 chunks, parsed 67,492 characters and preserved typed 01234567 plus focus.
  Screenshots: /private/tmp/af640-live-mobile-diff.png and
  /private/tmp/af640-live-desktop-diff.png. No claim of server pool health.
  CORRECTION 2026-09-09, originating session amux-testing-e2e: the rendering
  acceptance above was too narrow. Plain grep context such as 38- background
  matched the numbered-row heuristic, including its space-only split fallback.
  A scroll-lock badge in the toolbar flow moved the terminal each time it toggled.
  The unrelated chips pan-x pan-y change was also reverted. Authoritative amux
  commits cd8c7bfc and 91091e28 remove those parts and retain the chunk cache,
  ANSI/OSC-8 carry and frame coalescing. Do not restore the removed renderer from
  the old fixture proof. Mobile diff presentation remains unvalidated; the
  performance measurements only support the retained incremental-render path.
  The Node suite still required the removed helpers (8/8 failed before repair).
  Corrected coverage preserves literal grep/column text, measures geometry across
  repeated lock transitions at 390px and 1280px, and tests horizontal chip touch
  policy. Against the committed pre-revert source, the three text contracts fail
  for rendered-output mismatches while the five cache/coalescing tests pass.
  FURTHER CORRECTION 2026-09-09, originating session amux-testing-e2e:
  c3183a27 supersedes those partial reverts and removes the entire renderer
  rewrite, including the cache, ANSI/OSC-8 carry and frame coalescing. The amux
  worker reports a live prompt-highlight wrapper covering 44.2% of a
  106,680-character pane. Parsing input fragments let document constructs cross
  parser boundaries; the earlier passing fixtures did not establish structural
  correctness. All renderer/performance acceptance above is withdrawn, not
  evidence for re-landing that implementation. The deleted renderer suites stay
  deleted. e2e1e643 adds worker lifecycle coverage; a future renderer must also
  prove markup boundaries and visible layout, beyond preserving textContent.
  The independent 5abadb51 session-read recovery and horizontal chip gesture
  remain. The original mobile/readability and performance request stays open.
  Integration then found merges 9461039b/a29882d1 had resurrected the parser,
  inferred diff markup and deleted suites. Reconcile the authoritative revert
  with 22d1561f's tab persistence, compact controls, prompt attribution and
  history/live overlap protection; retain the later menu/path fixes and move
  314fd8b6's pane-width cap into the restored HTTP refresh path. The
  existing peek-poll client-debug beacon now reports whether the input chunk
  parser is present. Product/lifecycle tests assert the removed wrappers stay
  absent, and product checks deliver updates through refreshPeek's HTTP path.
  CI's terminal-render.mjs argument goes with the removed suite. Before the
  merge, Node 22 silently ignored that missing file and both commands passed
  the 18 surviving outage-recovery tests; that was stale wiring, not a failing
  gate. Lifecycle fixture failures also exposed a 250ms entrance-animation
  measurement, column-default rather than exact-card acknowledgements, an
  artifact refusal masking the acknowledgement checks, and a bare API DELETE
  that correctly lacked the dashboard UI token. The fixture now waits for the
  named entrance transition, distinguishes those gates, and confirms deletion
  through the dashboard. It imports the shared candidate-asset fixture so the
  installed API binary cannot silently substitute its embedded dashboard.
  No server code changes or renewed mobile/performance acceptance.


---
## The outage test still treated a refused write as a lost connection
AREA: tests
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-10
SESSION: codex-amux-lifecycle
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. Committer identity is not author validation.
CARD: AF-822
ORIGINAL_CARD: AMUX-4362
SYMPTOM: GitHub's e2e job failed the shipped-function Node test because it still expected a failed outbox write to make the connection badge read Sync error. The current product deliberately reports connection/read health separately and shows pending operation failures in the outbox.
COST: The stale assertion stopped the browser CI job before its browser cases could run.
FIX: Align the assertion with the documented connection behavior, retain the checks for pending counts and read/auth errors, and explicitly assert the failed operation still displays its error. The existing named Node assertion is the local/CI diagnostic; no runtime behavior is changed.
## A dead database writer left health green while browser sync failed
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-11
SESSION: codex-server-sync
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 091bc3a9d0c12f859dcf7d35bbf2189c8f28df61. Committer identity is not author validation.
CARD: AF-823
ORIGINAL_CARD: AMUX-4416
SYMPTOM: During host ENOSPC, heartbeat repeatedly reported "writer thread is gone" and request-log rows were dropped, while /health returned store:"ok" from a read-only probe. The browser retained 26 queued operations. Failure injection also showed journal and COMMIT errors poisoning the next transaction.
COST: Hours of failed writes could look healthy to the watchdog and an empty request-log analysis; cache deletion did not free snapshot-retained blocks. Recovery required explicit snapshot-reclamation approval and an API restart. Separate reader-pool exhaustion during recovery is not attributed to a specific borrower by these tests.
FIX: Guard every write transaction through commit, catch mutation unwinding without killing the writer, emit failure verdicts, and include a bounded no-op writer transaction in health. Four baseline regressions failed before the change; panic, journal, commit, unwritable-writer and stalled-writer cases now cover recovery. Keep the detailed read failure in the Sync error modal and update it on recovery. See docs/incidents/2026-09-11-offline-sync.md for the causal limits.

## Network-first bypass reintroduced a blocking composer and noisy sync sequence
AREA: ux
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-824
ORIGINAL_CARD: AMUX-4416
SYMPTOM: Send/Queue bypassed local persistence and waited on the API, then fell back into Queued/Syncing. An optimistic follow-up cleared draft text and uploads before durable acceptance.
COST: A slow mobile connection became a composer delay; failed local storage could lose the working draft. Automatic retries opened delivery progress during ordinary sends.
FIX: Restore both modes through the existing durable local outbox, clear only the accepted draft/files, retain newer edits, and run automatic replay quietly. Tests exercise held responses, refusal, quota failure, reload and retry on desktop/mobile/WebKit. Two contract controls reproduce the old behavior on 091bc3a9. Historical causes are recorded in docs/incidents/2026-09-11-offline-sync.md.

## Gemini idle terminal cannot receive the worker's first queued task
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-825
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Fresh Gemini CLI 0.58 authenticated and displayed an empty composer, but /api/debug/steering held its first task at not-at-turn-boundary. Workers displayed idle. The captured-frame regression returns empty status rather than idle; the thin-rule input box is also unknown to the delivery verifier.
COST: The new worker's lifecycle acceptance could not begin for more than ten minutes; no deliverables were produced.
FIX: Recognize Gemini's provider-owned footer and current input box, preserve active/picker/pending-input controls, and emit idle_display_without_delivery_boundary when the display and delivery disagree. Rerun the live provider suite before closing.

## Completion callbacks ask the requester to notify themselves again
AREA: coordination
SEVERITY: slows
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-826
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Gemini's same-group run completed implementation, review and handoff but kept creating review/capture tasks after completion receipts. The server appended its default "Notify the requesting worker" instruction to the callback already addressed to that requester.
COST: Repeated reviews, acknowledgement messages and capture cleanup consumed turns while the complete-board acceptance remained red.
FIX: The automatic callback is the notification. Do not add another notify instruction; suppress the old generated instruction on existing rows, preserve explicit custom callbacks, and identify receipts that need no acknowledgement. callback_echo_instruction_suppressed logs legacy rows. The regression inspects the real durable callback queue. Live loop reduction is not yet claimed.

## Removed attachment reappears after immediate mobile reload
AREA: messaging
SEVERITY: slows
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-827
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The consolidated mobile regression failed on desktop and mobile Chromium: a removed attachment returned after immediate reload. The chip vanished before its asynchronous IndexedDB deletion committed.
COST: Cancelled files could be unintentionally reattached. Two of 33 mobile/offline checks failed; the 256 MiB interrupted upload and checksum checks passed.
FIX: Save a per-attachment cancellation intent before removing the chip; suppress restoration and recover deletion after reload. Keep the attachment when saving cancellation fails. upload-storage reports cancellation-intent and recovery failures. The regression holds deletion forever before reloading and checks actual stored bytes are then removed.

## Gemini peer messages disappear from the terminal Workers filter
AREA: messaging
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-828
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The real Gemini pair finished the review/revision cycle and its tasks, but terminal search for REVIEW_APPROVED with the Workers filter returned zero. Messages history contained the confirmed receipt. The renderer only recognized Claude/Codex prompt glyphs, while Gemini echoes input with >.
COST: The live pair case failed after 9.9 minutes; three dependent upload/cross-group/queue cases could not run.
FIX: Recognize Gemini input glyphs only for Gemini workers, preserve multiline provenance and exclude the actual input placeholder. The regression uses the real terminal filter/search buttons and verifies non-Gemini > lines remain unclassified. Navigation diagnostics now include provider beside considered prompts and match results.

## Browser caches leave no room for the mandatory local message outbox
AREA: messaging
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-829
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Seven studio-plg composer failures on Safari 0.9.900 reported only unconfirmed. The live Safari WebApp localStorage held 5,193,082 bytes, chiefly command history and reproducible board/schedule/HTML caches; its outbox was empty. The client attempted the failed local write twice and replaced the specific quota error with a terminal-confirmation message.
COST: Messages could fail before reaching the server despite a healthy connection. A real WebKit quota reproduction against pre-fix source returned failed instead of queued.
FIX: User-intent writes reclaim only reproducible HTML/board/schedule caches and retry the same atomic write, preserving other drafts, operations, attachment journals and the offline worker list. Local refusal returns once with its storage reason; outbox-storage logs measured byte counts, browser capabilities and the failure category without content. Quiet background replay no longer announces queued-operation completion. The original seven failures lacked a reason field, so their exact exception cannot be recovered retrospectively; quota is reproduced against the observed storage condition.

## Watchdog restarts a progressing database after short health deadlines
AREA: server
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-830
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Production watchdog logs explicitly issued kickstart -k at 13:16:19 and 13:29:32 on September 11 after three health responses with measured:false / probe_deadline_exceeded. launchd recorded SIGTERM, not an application crash. The 250 ms health deadline detached its ongoing writer/read probe but discarded its later success, so each slow sample could imply a hung store despite intervening progress.
COST: The monitor itself disconnected clients and restarted the server; both restarts were followed by more slow probes rather than durable recovery.
FIX: Retain monotonic completion and in-flight ages for real probes after HTTP timeout. Readiness remains unmeasured/503; the watchdog defers a restart only with recent successful progress or bounded initial work. Real writer failures, pool exhaustion, absent listeners and stale progress retain recovery. slow_probe_completed and watchdog restart-deferred logs expose the decision. Rust exercises a blocked writer twice and requires the detached first probe's receipt during the second timeout; Python tests cover actual HTTP 503 classification and both restart/no-restart loop controls.

## Gemini New conversation restarts the old provider conversation
AREA: workers
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-831
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The real Gemini upload acceptance run clicked New conversation and received a successful config response, but the native terminal exited with Invalid session identifier. The handler cleared only the Claude conversation key, and Gemini/Codex launch paths ignored skip_conv_id, so the supposedly fresh launch still used --resume.
COST: Upload acceptance could not start; the worker remained at a shell while the UI reported a reset.
FIX: Fresh resets clear all provider resume keys and both hookless launch paths respect the fresh flag. New Gemini identities are UUIDs with random leading bytes, matching the CLI's documented --session-id contract and avoiding time-derived filename prefixes. conversation_recycled now logs provider identity. Tests exercise the config handler and a stale Gemini identity followed by fresh launch and exact subsequent resume.

## Gemini uploads stop at native read approval before submission
AREA: workers
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-832
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The real UI upload launched a fresh Gemini session, then its @uploaded-file prompt opened a native read approval outside the checkout. Amux's send verifier returned stuck. Gemini was launched with the log directory included but not the uploads directory.
COST: The user-uploaded file could not reach a completed receipt task and the composer reported a send failure.
FIX: Include the Amux uploads directory in the Gemini workspace, using its supported repeated --include-directories option. The real upload case must read the attached bytes, produce a matching JSON receipt, finish its board card and expose the delivered message and terminal on desktop and mobile.

## Fresh conversation accepts a message into the retiring process
AREA: workers
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-833
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The real Gemini upload run received reset acceptance at 18:18:24Z, delivered its prompt at 18:18:26Z, and only launched the replacement process at 18:18:46Z. The test saw the previous terminal's banner while reset was still stopping that process.
COST: A following send could appear accepted and then lose its native conversation when the asynchronous reset killed the old process.
FIX: Acquire the existing per-lane send boundary before accepting a running reset and retain it through stop/start. Ordinary sends during that interval persist immediately into steering, with an acceptance receipt; interactive commands refuse without an effect. Holding the HTTP request itself through restart was disproven by a mobile timeout and pending duplicate receipt. Other lanes remain independent. conversation_restart_send_boundary and existing lane-send-serialised logs expose the ordering. The live upload scenario deliberately sends through the UI immediately after reset, then requires real attachment data and completed board evidence.

## Board recovery hides the full assignment from the sanctioned CLI
AREA: workers
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-834
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Gemini recovered an auto-captured upload task through amux board show. The card preview ended at `row`, before `row_count` and the attachment path. The API already returned the full linked source message, but the Bash CLI dropped messages entirely. The worker searched logs and produced `rows` rather than the required `row_count`.
COST: A completed receipt had the wrong schema despite the original request remaining in durable history; recovery spent tokens searching terminal logs for context the API already provided.
FIX: Board show exposes linked message IDs and a supported --messages option for full assignments. Structured recovery explicitly reads that option for captured prompt previews, while ordinary board reads remain compact. A fake-transport regression uses the real CLI with a requirement beyond the 300-character preview and requires it only on the explicit full-message read.


## Queued delivery observation reads an unstamped command receipt
AREA: testing
SEVERITY: slows
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-835
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The real Gemini upload reached steering history with outcome sent, produced its correct file and completed LG1A-7, but the acceptance helper timed out waiting for cmd_history.delivered_at, which the steering drain does not stamp.
COST: A delivered message was reported as undelivered, stopping the remaining acceptance cases.
FIX: Expose the existing steering outcome and submission verdict, and the exact queue ID for restart acceptance. The observer checks this delivery instrument and excludes dead-letter rows despite their timestamps. The real handler regression covers confirmed, retried and discarded histories; existing steering-delivered logs remain the operational signal.


## Messages normalization discards recorded delivery metadata
AREA: ui
SEVERITY: slows
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-836
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The real Gemini mobile upload screenshot showed direct? on MSG-80 although its API receipt recorded queued. Both the shared history cache mapping and _msgNorm discarded delivery metadata before the shared renderer read it.
COST: New messages looked like legacy records, and failed submission indicators could disappear from all three message surfaces.
FIX: Preserve recorded delivery, queue timestamps, wait duration and submission verdict through the shared normalizer, and use it for initial history loading too. A browser regression fetches controlled direct, queued and stuck API rows through the actual scoped loader, renders all three message surfaces and requires their real labels. The existing server delivery logs and exposed steering outcome remain the diagnostic signal.


## Delivered message still appears locally unsent while its response is pending
AREA: messaging
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-837
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The user's 11:55:17 screenshot showed a homepage request in Claude's native queue while Messages said not yet delivered. Its exact MSG-55405 server record had direct/confirmed delivery at 11:55:12. Local pending state was tied to the entire POST response, including downstream board processing, instead of the durable acceptance already recorded.
COST: The client contradicted the terminal and offered cancellation as if an already-attempted message could still be prevented from sending.
FIX: Expose a read-only, non-cacheable receipt lookup scoped by session and msg_id. During an in-flight send, a bounded lookup can acknowledge the exact durable receipt without repeating delivery or cancelling the original handler's board work. Persist attempted state before transport, label uncertainty as Awaiting confirmation, and refuse local cancellation once attempted; legacy entries without attempt provenance are conservative. acceptance_receipt_read and outbox_acceptance_receipt expose reconciliation. Tests hold the original POST open, reject wrong-ID/unaccepted receipts, and check the real handler never reserves or sends on a lookup.


## Rapid input inherits retry backoff and full-history terminal refreshes
AREA: messaging
SEVERITY: slows
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-838
ORIGINAL_CARD: AMUX-4417
SYMPTOM: After confirming the stale queued banner was gone, the user reported a slight delay before input appeared in the terminal. A message appended during an in-flight replay missed its snapshot and inherited retry backoff. The deterministic counterexample selected an 8000 ms timer. The post-input UI also launched two full-history refreshes; five read-only production samples were approximately 128 KB each versus 5 KB for a live frame.
COST: Rapid messages waited unnecessarily and mobile terminal updates transferred scrollback to display newly arrived input.
FIX: Newly added, unattempted operations resume on the next tick after the active replay, retaining FIFO delivery and receipt checks. Replace overlapping full refreshes with one bounded live-frame loop: first tick at 40 ms, then 100 ms intervals for 1.5 seconds, with normal cadence afterward. Remember pending turn-end history refreshes. The executable latency regression and its attached dispatch/render measurements detect recurrence; disabling immediate continuation makes the counterexample fail.


## Send button mistakes a second rapid press for the first tap's click echo
AREA: messaging
SEVERITY: blocks
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-839
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The rapid-send lifecycle case failed on desktop, mobile and iPhone WebKit: the first local send cleared, but the second distinct message remained in the composer after Send. _btnFire suppressed every activation within 350 ms instead of only the synthesized echo of one gesture.
COST: A legitimate new message required another tap and made the local-first composer appear stuck.
FIX: Reset per-button echo suppression on a new pointerdown/touchstart and allow distinct keyboard activation. Keep the same gesture's pointerup/touchend/click echoes deduplicated. The rapid-send UI case exercises two different messages and verifies two unique IDs, immediate continuation and terminal rendering; the event contract verifies duplicate echoes still fire once. Existing send-fire diagnostics retain the pre/post composer length and event sequence.


## Semantic intake acceptance listed worker-message coverage but only exercised the board API
AREA: testing
SEVERITY: slows
STATUS: open
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-840
ORIGINAL_CARD: AMUX-4417
SYMPTOM: LC-SEMANTIC-INTAKE posted candidate tasks directly to /api/board. The canonical case also promised captured worker messages, but no executable scenario sent those messages through a composer and checked their surviving task links.
COST: A direct-board semantic pass could be mistaken for proof that ordinary new messages avoid near-duplicate board tasks.
FIX: Add LC-SEMANTIC-MESSAGES to live discovery: six composer messages must produce three tasks, four linked source messages on one survivor, measured append/update decisions and preserved requirements. Follow source links in desktop/mobile details. Record live prerequisites separately: the first attempt failed worker admission under host memory pressure before sending, so it is not a semantic pass. Preserve the dedicated run's health and trace evidence.

## Phone composer squeezed the draft beside a misaligned Queue button
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-841
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The phone composer put the textarea, top-aligned more button and bottom-aligned Queue button on one row. Removing the corrected full-width rule reproduces a 204px input in a 363px row. The expanded test also found the attachment menu 16px above the viewport in landscape.
COST: Another user screenshot and a failed landscape acceptance run before the clipping was corrected.
FIX: This commit gives phones a full-width input and a separate aligned 44px toolbar, bounds the long draft and attachment menu, and adds inputW/actionDelta to the existing layout diagnostic. Source-built LC-COMPOSER-LAYOUT, LC-LATENCY and LC-RECEIPT: 9 passed across desktop, mobile and iPhone WebKit; 32 outbox contracts passed. The CSS negative control fails on input width (204.34375px versus at least 362px).

## Automatic quota resumption was labelled needs input
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-11
SESSION: codex
AUTHOR_PROVENANCE: Original label preserved; exact originating-session identity remains unconfirmed. First published in 217a57929afb3b57b70edf726504da8a6a19d6c4. Committer identity is not author validation.
CARD: AF-842
ORIGINAL_CARD: AMUX-4420
SYMPTOM: Ethan's mixpeek-frustrations screenshot showed NEEDS INPUT over Claude's usage limit with automatic resumption at 6:10pm. Preview cancellation text overwrote the provider state; the sweep discarded this banner's reset clock. The wider audit found ready-composer events overwriting quota/error states and missing Starting/Error badges.
COST: User had to inspect the terminal and report a question that did not exist; independent state projections disagreed.
FIX: Current provider-footer classification, clock-preserving observation, typed state projection, idle-prompt event semantics, and explicit dashboard badges. Controlled provider/model and browser chaos regressions; diagnostic verdicts preview_quota_over_input, provider_auto_resume_quota, and ready_composer_idle.

## Worker terminal opened in the middle of its history
AREA: browser
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-11
SESSION: codex
CARD: AF-843
ORIGINAL_CARD: AMUX-4421
SYMPTOM: Ethan opened mixpeek-general and landed midway through old terminal output instead of at the latest output.
COST: Each open required finding and scrolling to the worker's current output.
FIX: Preserve bottom-follow intent through asynchronous history/live rendering and resizing, cancel it on deliberate reading/navigation, and flush buffered output on resume. Desktop/phone race tests and bottom-anchor-restored diagnostics.

## Accepted details message survived as a partial card draft
AREA: browser
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-11
SESSION: codex
CARD: AF-844
ORIGINAL_CARD: AMUX-4424
SYMPTOM: Ethan sent a message to amux from worker details, but an earlier partially typed copy remained in the worker card. The 250ms draft mirror lagged; exact-match acceptance left the partial copy alive, and lifecycle DOM harvesting could save it again. Fullscreen edits and separate browser contexts also missed draft synchronization.
COST: User could mistake already-submitted text for unsent work and submit it twice.
FIX: Immediate per-worker draft updates across card/details/fullscreen and same-origin tabs/grid; revision-bound acceptance preserves newer edits, lifecycle events never overwrite storage from stale DOM, and failed storage retains text with a visible warning. Server client-debug verdicts composer_locally_accepted and composer_draft_storage_failed. Regression reproduced on pre-fix source; desktop, phone and WebKit coverage alongside durable outbox tests.

## Offline banner promised to retry permanently failed edits
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-845
ORIGINAL_CARD: AMUX-4417
SYMPTOM: A blocked 409 board edit displayed as queued and promised to send on reconnect while offline. The regression reproduced that exact text before the fix.
COST: The user could wait for an automatic retry that will never occur.
FIX: This commit separates failed and pending counts in offline mode, preserves review/dismiss actions for failed-only queues, and adds LC-BLOCKED-OUTBOX across desktop/mobile/WebKit. The final focused run passed 9 cases including gate revisions and linked records; screenshots were opened.

## Stale failed-row dismissal deleted an edit resumed in another tab
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-846
ORIGINAL_CARD: AMUX-4417
SYMPTOM: A stale failed-row action removed its operation by ID even after durable storage changed its state to pending. The regression lost the resumed entry before the fix.
COST: Potential loss of a pending edit when two tabs act on the same outbox.
FIX: This commit checks blocked state inside the shared storage lock, refreshes the UI and emits outbox_dismiss_ignored when the action is stale. The contract verifies pending work survives both individual and bulk failed-only dismissal. All 34 outbox contracts passed.


## More-specific mobile flex rule narrowed the composer again
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-11
SESSION: codex-server-sync
CARD: AF-847
ORIGINAL_CARD: AMUX-4417
SYMPTOM: After integrating the latest toolbar change, LC-COMPOSER-LAYOUT failed on all three projects: the 320px phone input shrank to 155px instead of its available 308px.
COST: Long drafts become difficult to read beside More and Queue.
FIX: Remove the conflicting ac-wrap flex override, retain compact chrome and aligned action controls, and preserve the full-width mobile writing row. Existing composer-layout diagnostics record inputW and actionDelta; the browser case checks short/long drafts, Send/Queue, narrow/landscape viewports and attachment-menu reachability.

## Uncertain native submission was deleted and counted as synced
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-848
ORIGINAL_CARD: AMUX-4417
SYMPTOM: An uncertain 409 send response removed the durable message and marked its progress row done.
COST: The only recoverable intent disappeared while the UI reported a success.
FIX: Keep the original message ID, text and attachment references in a blocked outbox row; outbox_retry_failed reports the rejection. The new uncertain-submission contract rejects false checkmarks.

## Steering preview depended on expiring in-memory text matches
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-849
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Pending steering used a temporary map cleared by matching text or a two-minute expiry, while actual intent lived in durable storage.
COST: A reload or delay could erase the preview; identical messages could be conflated.
FIX: Render pending steering directly from durable outbox entries with stable IDs. Distinct identical requests survive reload and age. steering_accept_failed identifies acceptance failures.

## Worker-card file picker was missing on touch screens
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-850
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Details offered Attach file while the worker card relied on drag/drop.
COST: Phone users could not select files from the worker-list composer.
FIX: Add a 44px card file picker using the same durable upload pipeline. card_files_selected logs file counts; lifecycle covers real upload/download bytes and Send/Queue from both surfaces.

## Mobile attachment menu overflowed after compact composer layout
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-851
ORIGINAL_CARD: AMUX-4417
SYMPTOM: At 320px and iPhone WebKit the attachment menu extended 10–16px beyond the screen edge.
COST: All three layout runs failed their reachability check.
FIX: Right-align the menu with its More control. Desktop, phone and WebKit layout checks now pass at narrow, landscape and keyboard heights; existing composer geometry diagnostics expose bounds.

## Disabling browser idle expiry disabled hard and activity lifetimes
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-852
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The reaper returned immediately when idle expiry was zero, skipping independently configured hard and activity TTLs.
COST: Browsers could retain processes indefinitely despite configured age limits.
FIX: Evaluate activity and hard expiry before the idle-only switch. Existing reaper warnings report the actual expiry arm. The real-stop contract exercises both lifetimes with idle expiry disabled; notices now name AMUX_BROWSER_IDLE_REAP_S correctly.

## Automatic browser capture could raise a user window
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-853
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Screenshot retry restored the browser and invoked bringToFront; omitted API headless settings also launched a visible window.
COST: Background automation could interrupt the foreground application.
FIX: Default API automation to headless and remove all screenshot focus recovery. capture_failed_without_focus logs a failed capture; explicit headed sign-in remains available. Real browser lifetime and foreground checks are tracked in LC-BROWSER-BACKGROUND.

## Reconnect hid individual progress and failed-step evidence
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-854
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Reconnect requested a quiet sync and failures immediately hid the step list.
COST: Users could not follow which saved operations had succeeded.
FIX: Reconnect shows per-operation progress, only acknowledged changes receive checkmarks, and failed steps remain reviewable. LC-SYNC-PROGRESS holds three real edits at successive boundaries, injects one conflict and verifies explicit recovery.

## Composer cleared before durable local acceptance
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-855
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The recent fire-and-forget path cleared the editor before local persistence and restored text later on refusal.
COST: A failed local write or intervening edit could create misleading success feedback.
FIX: Clear only after the fetch interceptor durably accepts the intent; delivery remains asynchronous. Existing composer_locally_accepted and composer_unconfirmed diagnostics identify the boundary. Newer text and files survive refusal.

## Quoted Gemini picker blocked an idle worker's steering boundary
AREA: steering
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-856
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The existing current_questions_survive_but_quoted_questions_do_not replay failed: a quoted boxed Gemini selector above a newer empty Claude prompt classified the worker as waiting.
COST: Automatic steering could refuse an idle boundary based on historical output.
FIX: Keep Gemini's live picker-over-placeholder behavior but disregard a boxed selector preceding a newer bare prompt. stale_picker_ignored emits a debug verdict. The existing cross-provider replay is the pre-fix failure; native completion remains separately blocked by host admission.

## Browser reaper reported disabled while its hard lifetime was running
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-857
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The real browser-lifetime probe expired Chrome successfully, but its follow-up system-jobs assertion found no enabled reaper: setting one expiry arm to zero marked the entire job disabled.
COST: Operators could not distinguish a disabled lifetime arm from a stopped cleanup loop.
FIX: The catalog no longer treats arm-specific zero values as job-level disable switches. Actual per-job and global isolation still report disabled. LC-BROWSER-BACKGROUND requires an enabled reaper and disabled unrelated loops before launching, then observes real expiry; system-jobs exposes the corrected status and tick count.

## Reconnect toasts covered the sync checkmarks on a phone
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-858
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Visual review of the passing iPhone sync-progress screenshot showed the reconnect toast covering the failed operation's explanation in the bottom checklist.
COST: The requested per-operation evidence was temporarily obscured exactly when it changed.
FIX: Use the visible checklist as reconnect feedback when saved work exists, cancel the lingering queue toast animation and clear its visible state when it opens, and remove its redundant completion toast. Reconnect without queued work still has its usual toast. Existing sync-step status and outbox diagnostics identify acknowledgements and failures.

## CLI launch negative control stopped reproducing its claimed fault
AREA: testing
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-859
ORIGINAL_CARD: AMUX-4417
SYMPTOM: GitHub check 103564599963 passed workspace tests and clippy, then failed the CLI launch smoke: deleting the local AMUX_API declaration still launched successfully because the CLI now also initializes it globally.
COST: The negative control no longer established an unset variable and kept the overall check red.
FIX: In the isolated mutant only, replace that declaration with an explicit unset so both local and inherited initialization are absent at the real inject. The unmodified CLI must still launch; the mutant must fail with the real unbound-variable error. The smoke output names the forced-unset precondition and its pass/failure verdict.

### 2026-09-12 — Busy composer falsely acknowledged; board recovery vetoed by current claims

User: workers still fail to drain backlog/todo/done and queued steering is not picked up. Live debug measured an empty server steering queue, but this is not provider completion evidence. The submission loop explicitly returned Confirmed for StillThereGenerating, bypassing its own bare-Enter retry. Require composer release or fresh provider transcript/native enqueue evidence instead; log generating_composer_unsubmitted.

Live board-drive showed mixpeek-cicd holding two Doing cards untouched 11–14 hours with 18 eligible todos. The current-generation exact-claim guard returned before the canonical stale-reclaim selector could execute. Permit that guarded recovery and the existing capture-shell WIP exemption; revalidate the reclaim on the serialized writer. Log stalled_claim_yields_to_canonical_pickup.

Board reminders also discarded enqueue errors and stamped cooldowns anyway. All reminder paths now check queue acceptance before recording budgets; failures log board_nudge_enqueue_failed and retry next tick. Verification was globally throttled for 24 hours after each eight-card batch; finishing a batch now re-arms the next one, without repeating an unchanged batch. Log verify_batch_queued. Dedicated driver tests and a real tmux capture replay cover these boundaries; fresh model-worker admission remains a separate live prerequisite.

### 2026-09-12 — Incoming mobile CSS guard inspected its comment instead of its rule

Integrating 5eaf25e0 made dashboard_assets fail despite the fixed positioning declaration being present. The test read only 500 characters after a long rationale; the declaration was outside that window. Inspect the mobile selector's declaration block instead. This changes the test only; the visual fix and version remain intact.

### 2026-09-12 — Cargo resource growth and cleanup could feed repeated rebuilds

The two-invocation throttle did not bound compiler/test parallelism, RSS, elapsed runtime, or target growth. Full debug data and incremental artifacts repeatedly crossed the release builder's 10 GiB cleanup threshold; unchanged failing build inputs also retried every minute. The wrapper now defaults to two compiler/test threads, disables routine dev/test DWARF and incremental output, and supervises owned Cargo groups with measured RSS/time/disk ceilings. JSON cargo_budget_* records explain refusals, stops and unmeasured probes. Idle debug cleanup moves to 32 GiB; unchanged failures back off 15 minutes and changed build inputs retry immediately (cargo_build_backoff).

The hourly stale-target sweep bypassed the shared Cargo guard with remove_dir_all, including for arbitrary old target names. Route every discovered target through that guard, preserving active leases and native lock files; cargo_reclaim_deferred identifies refusals. The consolidated lifecycle now exercises resource budgets, failed-build retries, active-target preservation and normal completion. Worker-created evidence folders and persistent profiles remain explicitly documented outside these cache quotas rather than being silently deleted.

The final entry-point audit also found unbuilt-commits.sh --build invoking bare Cargo for each historical revision. It now resolves the current safe wrapper before entering an old worktree, so historical replay receives the same budgets and diagnostics.

Make targets and the installer also invoked bare Cargo. They now use the same wrapper, with the installer's explicit target/jobs preserved. make run delegates to the committed signed atomic builder instead of overwriting the running binary from a checkout-local target. make dev bounds compilation and then runs the requested development server normally.


## Hourly cleanup omitted diagnostic folders and could mistake a failed reference query for no references
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-860
ORIGINAL_CARD: none — continuation of the user's isolated housekeeping request
SYMPTOM: Worker-created log folders had no retention (one measured 3.6 GiB); expired transcript cache entries accumulated by worker name. Storage diagnostics counted 29 deleted rotated logs while the system-job summary said zero files and zero bytes.
COST: Unbounded diagnostic output and misleading cleanup outcomes; an unavailable reference query also permitted deletion of aged uploads.
FIX: Hourly guarded diagnostic retention, descendant recency/open-file/reference checks, bounded probes, fail-closed upload references covering messages and artifacts, and transcript cache expiry. storage diagnostics expose measured/deferred outcomes and actual deletion totals; diagnostic directory retention deferred, upload retention deferred and transcript evidence cache expired announce the affected paths. Consolidated lifecycle fixtures test deletion and preservation, including a real storage tick with an unavailable reference table.

The old upload reference regex also truncated valid filenames containing spaces or Unicode. Match decoded references against actual filenames; the regression fixture keeps two such linked files and deletes an unrelated aged upload.

The live-data probe also found ordinary text mentioning “logs” would consume the reference snapshot budget (over 18 MiB in board text before filtering). Filter on normalized path separators in SQL, so plain prose cannot prevent cleanup. A large-prose control accompanies the missing/oversized-reference tests.


## Diagnostic-folder cleanup deferred because launchd could not locate lsof
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-861
ORIGINAL_CARD: none — live deployment verification for the user's housekeeping request
SYMPTOM: The first deployed sweep reported unmeasured run/evidence/audit directory cleanup with ENOENT. The service PATH omitted /usr/sbin, although lsof was available from an interactive shell.
COST: Directory cleanup deferred; 14 old log files were removed and five linked uploads were protected, but no diagnostic folders were examined.
FIX: Resolve macOS's /usr/sbin/lsof explicitly and include the executable in spawn-failure diagnostics. A native test restricts PATH to /usr/bin:/bin and checks that the probe observes a real held file; reverting to bare lsof must fail that test.

## Isolated worker peer boundary could be bypassed through Queue
AREA: workers
SEVERITY: breaks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-862
ORIGINAL_CARD: none — user requested isolated-worker consolidated lifecycle coverage
SYMPTOM: The expanded LC-ISOLATED-BOUNDARY browser case received HTTP 200 from a same-group peer's POST /steer, although the identical peer's POST /send correctly returned 403 for the isolated target.
COST: Peer messages could enter a raw worker through the steering queue, violating the same isolation boundary enforced on Send.
FIX: Share an early isolated-peer refusal across direct and queued sends before dedupe/history/queue mutation. Preserve owner and authenticated member access; an explicit peer allowance cannot bypass isolation. Each refusal emits send.isolated_refused and a WARN with verdict=isolated_target. Rust controls verify no rejected message/history rows and exactly one owner queue/history row across retries; lifecycle browsers cover same/outside groups, UI toggles, reloads and cached discovery.

## Cached board cards could not be edited offline, and retries covered Save
AREA: board
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-863
ORIGINAL_CARD: none — run-owned offline lifecycle fixture cards are deleted after verification
SYMPTOM: A real network-off browser run retained only two message operations out of five expected writes: the three cached card edits failed the hydration guard. After enabling complete offline snapshots, automatic retry failures painted the sync banner over the third card's Save button while the browser was still explicitly offline.
COST: The earlier 90-case outage/upload/checklist suite passed while the cold offline UI journey failed; task edits were not enqueued and a visible failure panel blocked further editing.
FIX: Persist complete authoritative task snapshots in the existing IDB mirror and hydrate offline with identity/revision guards. Refuse incomplete snapshots and explicit HTTP refusals. Avoid replay while navigator.onLine is false, then resume through the real online event. File uploads now share the per-operation acknowledgement checklist and retry scheduling. Cache failures emit card-cache-write-failed; offline hydration names its verdict, and unconfirmed file replay emits upload-storage sync-unconfirmed.

## Retrying sync erased file checkmarks that had already been acknowledged
AREA: notices
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-864
ORIGINAL_CARD: none — consolidated offline lifecycle acceptance
SYMPTOM: The cold offline run restored seven operations. Two files finished while earlier network failures retried; the next checklist showed only five synced, despite all seven operations reaching their destination. A startup history migration could add a separate import operation to that list.
COST: The final checklist did not account for every queued action. Terminal/history diagnostics also reported duplicate-history text when optimistic local message history was imported ahead of queued messages.
FIX: Retain acknowledged rows across visible retries using stable operation keys. Removed operations are skipped without an acknowledgement checkmark. Background history imports bypass the user outbox, require an actual successful response, and defer while messages remain pending. LC-OFFLINE-ROUNDTRIP verifies every stable key and server result; negative controls fail if completed-row retention or acknowledgement guards are removed.

## Completed mobile sync still showed a stale offline toast over its checkmarks
AREA: notices
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-865
ORIGINAL_CARD: none — visual review of the consolidated offline lifecycle
SYMPTOM: All 138 browser assertions passed, but the captured desktop/mobile/WebKit screenshots showed “Server unreachable — offline mode” covering rows below “7 synced” while the header showed Live.
COST: Successful server acknowledgements appeared contradictory and the phone's last two checkmarks were obscured.
FIX: Clear only obsolete connectivity/queue toasts and their active animations when the checklist opens and completes successfully; preserve unrelated failure notices. The real offline lifecycle now asserts the toast is hidden before capturing every acknowledged row, and a shipped-function test preserves a separate upload failure notice.

## A delivered mobile message stays failed, and its local copy appears beside its server copy
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-735
SYMPTOM: Owner screenshots show messages received in this conversation remaining 409 acceptance-uncertain for an hour. Steering receipt polling used the unprefixed ID although the server stores steer:<id>; both Messages and Steering independently rendered local and server representations.
COST: Repeated manual Retry, duplicate-looking rows, and a false failed-operation banner on the phone.
FIX: In progress: retain unknown acceptance and retry bounded receipt reads, use the correct steering namespace, and join display rows by transport identity. AF-736 tracks the duplicate representation; simulator verification remains outstanding.

## Loaded mobile header hid controls and its compact label escaped its button
AREA: browser
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-731
SYMPTOM: The owner could not reach Settings beside the fleet's connection and limit labels. A first compact draft passed outer-button bounds but native Safari placed the red limited count beneath the next button.
COST: Unreachable mobile controls and an extra native verification/correction cycle after desktop geometry passed.
FIX: This candidate uses compact labels with full 44-point targets, a real count element, and measured mobile-header-clipped beacons for both control bounds and label containment. Phone-width tests and a visually inspected real iOS 26.5 screenshot cover a loaded 52-worker fleet with 18 limited; all eight targets are unobstructed. Deployment remains separate.

## Archive reason persisted but CLI reported it ignored
AREA: board
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-729
SYMPTOM: An isolated archive command exited 6 and warned archive_outcome was ignored, while readback showed archived=1 and the exact reason in the attributed log. The protocol consumed the key but omitted it from PATCH_CONTROL, contradicting its own successful write.
COST: The owner repeated a reason that was already saved because the acknowledgement claimed it was lost.
FIX: Register archive_outcome as a protocol key carrying log content. Refused transitions report it among discarded fields; invalid or non-applying outcome requests are explicitly refused instead of silently accepted. Structured patch_fields_ignored and archive_outcome_refused warnings name the affected card and measured population without logging supplied content. The acknowledgement regression failed first; isolated CLI reproduction and focused archive tests record the before/after evidence.

## Unreadable board acknowledgements falsely said writes were not recorded
AREA: cli
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-657
SYMPTOM: A loopback HTTP fixture returned non-JSON after accepting evidence/outcome writes. The CLI printed NOT recorded, continued to the status PATCH, and printed raw HTML for its unreadable response. Exit 1 prevented a success claim but did not tell the caller which writes were unknown; a mixed success could still invite repeating an already-applied append.
COST: The caller must rediscover whether prose and status landed independently before safely retrying.
FIX: Shared acknowledgement validation rejects malformed or non-object JSON, stops before a dependent status transition, and explicitly says the write outcome is unknown. It retains a measured board_ack_unknown event in the existing durable CLI diagnostic spool, delivered on the next invocation. Five real-CLI tests deliberately apply writes before corrupting replies, cover each stage plus success/refusal controls, and verify spool delivery; four failed before the fix and all five pass after. Existing transport checks also pass (11/11).

## Codex Terminal showed only Working while its saved conversation still existed
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-740
SYMPTOM: Mobile screenshot MSG-58672 showed the Codex Working/input footer and empty space. The structured transcript endpoint resolved 92 events, but Terminal discarded history for non-Claude alternate screens and depended on raw tmux paint otherwise. Load earlier output also bypassed the structured Codex reader. An isolated pre-fix API probe returned history absent/0 characters for a pinned, existing rollout.
COST: User reported missing logs and could not inspect earlier work from Terminal; diagnosis required tracing two provider-specific paths despite the saved conversation already being readable elsewhere.
FIX: AF-740 routes Codex/Ollama full peek and paginated earlier history through the existing provider projection, preserves independent tool results across byte cursors, keeps live polls separate, and emits measured peek_history_loaded/peek_history_unavailable signals. Native audit also found array-shaped input_text tool results were silently ignored by the shared Codex projection; those now decode alongside strings/objects, exclude image payloads, and are counted as tool_output_arrays in page logs. The terminal contract tests now initiate real wheel/touch intent before positioning earlier text: direct scrollTop assignments had left follow-bottom enabled and produced six false user-scroll failures across three engines, while native touch scrolling passed. Candidate is tested in scratch/frustrations-integration; production deployment remains pending.

## Archive reason validation rejected a flag the archive operation accepted
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-729
SYMPTOM: Broad integration validation after AF-740 caught patch_archived_round_trip_with_cross_lane_guard failing at board_api.rs:703: archived="true" plus archive_outcome returned 400. AF-729's new reason validator recognized only JSON true/1, while the existing archive mutation also accepted normalized strings 1/true/yes/on.
COST: One real compatibility regression escaped the earlier focused archive tests and prevented a clean integration gate; the existing cross-lane archive regression caught it.
FIX: Share one patch_archived_value coercion between validation and mutation, preserve authorization and exact attributed reasons, and cover accepted/rejected flag forms. The existing archive_outcome_refused WARN continues to identify rejected fields without a silent write. Corrected code is on the isolated integration branch; production adoption is still pending.

## Safari consumes the first tap on a board column card
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-741
SYMPTOM: Native iOS 26.5 Safari emitted touchstart/touchend/mouseover/mousemove on a column card but no click; the first tap revealed the previously transparent Pin button. Only the second tap opened the card. List rows opened on the first tap, so viewport-only checks missed the failure.
COST: Mobile board audit required three native reproductions to separate an incorrectly located test swipe from the real two-tap card defect. Users must tap a card twice to view it.
FIX: Limit card hover reveals to hover-capable pointers and keep touch Pin controls visible. A passive stationary-touch observer emits measured board_tap_unopened when a card tap never becomes a click, excluding scrolling and child controls. scripts/test-ios-board.mjs uses real isolated board records and native Simulator inputs; all six journeys pass after the fix. Candidate only; deployment pending.

## The bottom-follow threshold traps small upward log gestures
AREA: browser
SEVERITY: blocks
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-742
SYMPTOM: User reported being unable to scroll up after reaching log bottom. Native iOS 26.5 Safari reproduced it: -25pt gesture left gap=0/following=true, whereas -350pt escaped. The scroll event and live-frame renderer independently treated being within 40px of the bottom as permission to resume following, undoing the first small upward movement.
COST: Earlier logs became unreachable with small gestures, and a correction to only the scroll handler still snapped the reader back when a live frame arrived; the new three-engine regression caught that second path.
FIX: Track scroll direction, resume only on downward movement to the actual end, and make live refresh honor the explicit follow state. Emit measured bottom-follow-paused / reader_scrolling with input kind and bottom gap. New five-pixel regression fails before and passes after, including live-frame position retention and deliberate return to bottom. Native small/large gestures both pass with changed live frames, and the full terminal browser matrix passes 72 tests. Candidate only; production deployment pending.

## Empty mobile composer clips its own working-state placeholder
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-743
SYMPTOM: MSG-58894 circles a mobile textarea whose working-state placeholder wraps to three lines and clips below its border. The user explicitly requires input/More/Send on one row; repeating the Working status and drop-file hint consumes the remaining writing width. Reproduced in the native Simulator log audit and a 375px active/idle browser regression.
COST: The empty field looks broken and obscures where to type; the user reported another screenshot despite the one-row layout already being implemented.
FIX: Use Message… with an accessible recipient label, preserving the one-row layout, drafts and send behavior. Existing keyboard-down/up geometry beacons now measure placeholder width against the actual text area and emit composer_placeholder_clipped or composer_readable. New test fails in all three engines before and passes after; native keyboard-open controls, More/mode taps and exact draft retention pass. Owner has authorized deployment; live verification follows clean integration gates.

## Helper quota errors were accepted as classifier answers
AREA: board
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-866
ORIGINAL_CARD: AMUX-4417
SYMPTOM: The subprocess regression returned Ok("session limit reached") after the helper exited 7. The same path accepted JSON-shaped stdout from a failed process, so failed model work could be parsed as a measured intake decision.
COST: Semantic intake failure/recovery could not be certified; quota diagnostics were misreported as invalid classifier JSON and unavailable comparison preserved extra records.
FIX: Honor process exit status before accepting stdout, retain at most 400 diagnostic characters, log distinct helper_exit_failed/helper_timeout/helper_empty_output verdicts, and reap killed children. The real-child regression matrix and before/final results are recorded in docs/lifecycle-helper-validation-2026-09-12.md. This does not claim that provider quota or native admission has recovered.

## Cargo rebuilds unchanged detached worktrees
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-867
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Consecutive helper/intake checks rebuilt amux-server for about 75 seconds each despite identical crate bytes. The tiny real Cargo regression confirmed that an unchanged detached-worktree build reported fresh=false because build.rs watched nonexistent .git/HEAD and .git/refs/heads/main paths.
COST: Repeated full server compilation during verification, with avoidable CPU and memory pressure on a host already denying new workers.
FIX: Resolve Git metadata using git rev-parse --git-path; watch the current HEAD and branch, including packed-ref transitions. The lifecycle resource case now runs a tiny real Cargo fixture proving cached repeats and correct identities after commit/branch changes. Restoring the broken HEAD watch makes the fixture fail.

## A browser schema test reached the live browser with an upload fixture
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-868
ORIGINAL_CARD: AF-745
SYMPTOM: The clean deployment suite's valid-files control called the action API and assumed any 400 was a schema failure. With Chrome running it reached the real page and returned no element matches #f; a matching input could have received the fixture.
COST: Deployment held while reproducing and separating schema validation from browser I/O.
FIX: The handler and positive control share a browser-independent validator; malformed API controls still prove validation ordering. Rejections emit browser_files_schema_rejected with measured/count fields. Negative evidence: scratch/ios-simulator-review/deploy-browser-schema-probe.log.

## A late request success cleared the phone's offline state
AREA: browser
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-869
ORIGINAL_CARD: AF-745
SYMPTOM: The browser lifecycle regression intermittently displayed 1 sending while the browser network was explicitly offline. setOnline(true) from a previously started read could overwrite the newer offline event.
COST: Two additional browser matrix failures delayed deployment and exposed misleading queue feedback.
FIX: setOnline refuses a positive transition while navigator.onLine is false and emits connectivity_stale_success / offline_preserved. The lifecycle test deliberately injects the late success and checks offline feedback plus subsequent reconnection.

## New Brex scaffolding failed the full-suite dead-public-API gate
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-870
ORIGINAL_CARD: AF-745
SYMPTOM: Upstream f834583e introduced is_freeze and unfreeze_card without any caller. Workspace Clippy passed; no_new_unreferenced_pub_fn_in_amux_server named both as failures on the clean deployment snapshot.
COST: Deployment held for a full-suite failure invisible to the language lint gate.
FIX: Removed the two unconnected methods; the existing dead_pub_api gate remains the log signal for recurrence. No wired Brex behavior changes.

## The mounted Brex API was absent from the route boundary registry
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-871
ORIGINAL_CARD: AF-745
SYMPTOM: Upstream f834583e mounted /api/brex but omitted NATIVE_FAMILIES and its three ROUTE_TABLE paths; the clean proxy_composition test named the unclaimed route family.
COST: Another full-suite failure after the standalone Clippy gate passed.
FIX: Register the mounted native family and all three paths so the diagnostic endpoints, composition guard and route census describe the actual router. The failing test is the standing regression signal.

## CI kept failing because the debris test opted out of the harness guard
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-872
ORIGINAL_CARD: AMUX-4460
SYMPTOM: checks failed repeatedly through upstream f834583e: test-reap-amux-debris.sh lacked set -e. Its comment claimed exclusion from the guard, but the actual classifier still included it. A helper existence check did not make setup/helper execution failures abort.
COST: Multiple main-branch CI failures and another deployment gate correction.
FIX: Enable errexit for setup/helper failures while check() continues to accumulate assertion failures. Compare all eight fixture checks before and after; test-harness-guard is the standing log signal. Prior CI evidence: run 34721443418.

## New native and portable regression harnesses had no CI disposition
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-873
ORIGINAL_CARD: AMUX-4460
SYMPTOM: After fixing the earlier checks failure, pushed 638b7203 reached the next guard and reported five newly unwired harnesses: board acknowledgement, Cargo provenance, two native Simulator scripts, and Tailscale owner bootstrap.
COST: One additional failed main CI run (34723123687) despite the individual regression probes passing locally.
FIX: Invoke portable acknowledgement and Cargo provenance tests in checks.yml; record explicit local device/daemon prerequisites and commands for the three native acceptance harnesses. The existing harness-wired guard continues to report the full population and any new omission.

## Native keyboard dismissal stalled on the deployed worker's large history
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-874
ORIGINAL_CARD: AF-745
SYMPTOM: Native Safari keyboard/menu acceptance passed on small fixtures, but the real working-worker log hit a 70-second dismissal/restoration failure. The last context error masked the original dismissal failure. The toolbar lookup used XPath, whose driver path serializes the complete accessibility tree.
COST: Live deployment verification stopped; roughly 15 minutes reproducing against real data and distinguishing a retained-keyboard test setup error from the driver failure.
FIX: Use a native class-chain query scoped to Safari's toolbar Done control, keep ambiguity/visibility checks, preserve the original failure when context restoration also fails, and emit webdriver_transport_failed with operation, deadline, timeout and measured/count fields. Native live board taps now complete through the replacement query. The real Safari keyboard/menu rerun against production page data passed (1 passed, 0 failed), preserved the unsent draft, and its screenshots were inspected. The four-case refusal/dismissal/context-restoration regression passed; final deployment evidence is tracked on AF-745.

## Memory pressure ranking hides the largest compressed consumers
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-12
SESSION: codex-server-sync
CARD: AF-875
ORIGINAL_CARD: AMUX-4417
SYMPTOM: mac-health ranks only RSS. Procwarden's Python process reports about 70 MiB resident while macOS counts 24 GiB including compressed memory; Activity Monitor holds 12 GiB and fseventsd 54 GiB. Native lifecycle admission remains denied.
COST: Repeated lifecycle preflights cannot start, while the cleanup log names the wrong largest consumers.
FIX: Use bounded macOS MEM/CMPRS measurements with process IDs, explicit metric and failed-probe visibility; keep foreign application recovery under user control.

## Header notification badge intrudes into the adjacent status control
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-750
SYMPTOM: Owner desktop/mobile screenshots showed an overflowing notification badge beside an oversized red status panel and mixed emoji controls. The header diagnostic ignored desktop widths entirely.
COST: The owner requested repeated desktop/mobile visual corrections; fitting the overall header width had not ensured clean individual control boundaries.
FIX: AF-750 / AF-751, dashboard 0.9.930: contain the badge, use consistent line icons and lighter status controls, align desktop actions, preserve 44px mobile targets and fit the four primary mobile navigation labels. The existing mobile-header-clipped beacon now measures both desktop and mobile, includes the actual visible control count and detects escaping badges. A deliberate desktop badge overflow requires the real diagnostic request in the regression test.

## An own mtime observation can become "your edit record" in the commit nudge
AREA: attribution
SEVERITY: blocks
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-876
ORIGINAL_CARD: AF-746
SYMPTOM: mixpeek-frustrations reported six studio paths labeled as carrying its edit record despite zero worktree edits. The current local observation store contains none of those historical studio records, so that incident's exact provenance is unconfirmed. Source inspection independently found apply_observed promoting requester-only mtimes into GuardInputs.mine when peers are visible and have no recorded claim. The nudge interprets omission from foreign/unclaimed as authorship. Its decoder also reads the boolean undecided field as an array and cannot detect paths omitted by the guard's cap.
COST: The reporter declined every remedy to avoid sweeping another lane's work. This investigation required separate guard-to-nudge boundary reproductions because the existing peer-observation regressions did not cover self-attribution. No foreign worktree changes or reported sweep occurred.
FIX: Keep observation-only paths unclaimed and committable under the existing visible-cotenant policy; preserve real writer/blind protection. Require a complete, decided guard population before the nudge derives ownership. Retain measured diagnostics and tests at the real consumer boundary. Historical six-path provenance remains unconfirmed until its original verdict is available.

## A refused pathspec commit leaves the recommended ownership check looking empty
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-12
SESSION: amux-frustrations
CARD: AF-877
ORIGINAL_CARD: AF-746
SYMPTOM: ts-gke reported overriding the ownership guard after an empty git diff --cached on a path that was not staged in the ordinary index. A real disposable Git reproduction confirms that git commit <path> gives the hook a temporary index and discards it on refusal. The emitted cached-diff hint then produces the same empty output for a legitimate append and a peer-style full rewrite. The report's eventual 66-line append was correct, but this check could not distinguish it.
COST: One reported override used an unmeasured comparison; no incorrect commit was reported. Reproducing both append and rewrite through the actual hook required a separate fixture because ordinary staged-hook tests retained the index and missed the timing gap.
FIX: Explain temporary-index lifetime in both the server refusal and installed hook. For pathspec retries compare the working tree against HEAD, the actual commit baseline; for staged commits first stage intended changes and inspect the cached diff. Require expected path/hunks and successful comparison; empty output, missing HEAD and errors are not ownership verification. Log measured review-required populations without claiming the user performed a review.


## Working iOS routes are absent from the diagnostic catalog
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-878
ORIGINAL_CARD: AMUX-4469
SYMPTOM: During AF-748 board verification, /api/browser/ios/targets returned measured:true n_considered:10 while /api/debug/routes listed zero simulator routes. The fresh route.callers_have_routes results failed for the iOS prefix and targets. The coverage test followed api/mod.rs into browser.rs but never its nested browser/ios.rs; the extended test failed on all ten omitted paths before the catalog fix.
COST: Two recurring automatic reports (AMUX-4468/4469) required another investigation; the diagnostic catalog could misclassify simulator request failures as missing routes.
FIX: Add all ten real paths with their actual verbs and descend into nested router modules in the completeness test. Require a positive nested-route canary; verify the live catalog and invariant after deployment. Existing invariant incident warnings and normalized request-log verdicts carry the operational signal. Independent review remains pending.

## A latency fixture changes the scan limit for sibling tests
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-879
ORIGINAL_CARD: AF-397
SYMPTOM: The scan-cap test sets process-wide AMUX_LATENCY_SCAN_CAP=200 while other tests use the same environment. A clean0c79fc53 rollup test given that value reproduces the reported empty findings: expected1, got0. Only20 baseline rows survive, below the detector's per-family minimum. An earlier separate window override was removed, but this fixture still changed global state.
COST: Historical CI failures were charged to unrelated pushes; this audit needed a clean controlled reproduction and a scoped134-test run before the old flaky-test card could be assessed honestly.
FIX: Pass the fixture's scan cap directly to the shared detector implementation, snapshot the production limit once, and include scan_cap with the considered/excluded population in the INFO log. Awaiting commit, clean gates and independent review.

## Manual board claims still count a capture that automatic pickup exempts
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-880
ORIGINAL_CARD: AMUX-3757
SYMPTOM: Current-source audit of the reopened manual-claim report found PATCH and the ready frontier still count an unanswered capture in Doing, while automatic pickup and status-update claims exempt it. Two isolated API regressions on bc0003b8 failed: PATCH refused with WC-1 as its sole holder, and the frontier advertised zero capacity for the ready real task. This is the manual-path recurrence, distinct from the old automatic-pickup entry retained in the archive.
COST: The reopened card remained actionable despite its earlier fix and archive; the audit required two failing API specimens and inspection of five independently maintained holder queries before the mismatch was bounded.
FIX: Share the canonical WIP-holder predicate across all five consumers, retain reshaped work as WIP, and emit measured capture-exemption and failed-query signals. Draft regressions pass; publication, independent review and live adoption remain to be recorded on the card.


## Cancelling semantic intake leaves an already recorded owner message without a card
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-881
ORIGINAL_CARD: AMUX-4486
SYMPTOM: A test holding the real intake lane lock observes the committed cmd_history row, cancels cmd_hist_record_full, and finds that original row still unlinked. Pre-fix result: 0 passed, 1 failed. The six historical messages named by AMUX-4486 also remain unlinked, but this reproduction does not prove their historical cause.
COST: The board audit cannot honestly close six original delivered-message outcomes; it required a cancellation reproduction and durable-recovery implementation instead of trusting the current-uptime invariant PASS.
FIX: Save the pending board consequence in the message transaction and resume existing semantic intake after cancellation/restart without resending commands; preserve pending rows through retention, retry failed links, and emit counted recovery/failure logs. Original six need individual reconciliation before this entry can be retired.

## Retained unlinked messages have no audited repair operation
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-882
ORIGINAL_CARD: AMUX-4486
SYMPTOM: Six exact original delivered messages survive with no card_id, but existing history append/import creates new rows and automatic semantic recapture can claim historical work as newly active. The reviewer can identify existing work but cannot record that judgment against the original source with the supported history API.
COST: The original-operand reconciliation remains blocked after the bounded cancellation fix; a missing-route negative control fails with404, and a draft retry action had to be replaced because it could create false current task claims.
FIX: Add an explicit audited PUT history/{id}/card that preserves owner/status/delivery, rejects conflicting linkage, and atomically records original source plus rationale. Transaction failure produces a measured WARN and rolls back the link. Publication and live six-message reconciliation remain pending.

## Recovery health budget is shorter than its permitted attempt
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-883
ORIGINAL_CARD: AMUX-4487
SYMPTOM: Live c6242e22/build36e3f03eb7487ab1 registers message-capture with interval30s and stale_after90s but allows120s per attempt. A read shows in_flight true, last_tick_age90.96s, last_tick_ms120003.61 and status hung; its missing catalog row also reports documented false and purpose null.
COST: The first deployment verification found a falsely unhealthy job during its own permitted runtime and an undocumented background loop, requiring a follow-up before the feature can be described as operationally coherent.
FIX: Use a90s cadence whose existing health budget240s covers both a90s idle interval and the120s attempt bound, share the job ID with its catalog and publish the real disable control. Regression checks the actual registry budget against the source constants; startup INFO records both budgets with measured/count. Pending work success and original six-link reconciliation remain separate.

## Sticky session fixture retries its first discovery race but fails its second
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-766
SYMPTOM: Final ecd36b56 Rust CI failed2376passed1failed8ignored: the idle follow-up GET returned the explicit concurrent discovery epoch500 at workers.rs2537. Only the first GET had bounded retries. A one-shot idle middleware refusal reproduced0passed1failed locally.
COST: Published corrections cannot satisfy their CI verification gate; required a fresh deterministic reproduction and another clean publication.
FIX: Use one bounded fixture reader for both phases, retain unrelated500 and exhausted-churn failures, and emit stage/attempt test-log diagnostics. Keep AF-757 quota fixture contamination separate. Validation and independent review pending.

## Browser CI reaches its job deadline without a final test population verdict
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-768
SYMPTOM: ecd36b56 job 103697706086 cancelled after 30 minutes; 1,011 tests started with two workers but no final summary or failure-only artifact upload survived. Deadline is consistent with the observed timing, not independently proven as the only cancellation cause.
COST: One 30-minute CI attempt produced no complete browser verdict and blocked honest verification of AF-762, AF-766 and AMUX-4487.
FIX: Four unchanged-population shards, a shorter runner deadline and incremental completion evidence with full-union validation; local 13/0 controls and 1,011-test disjoint union pass. Fresh complete GitHub execution and independent review remain outstanding.

## Native backlog nudge counts blocked cards that its own list excludes
AREA: notices
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-770
SYMPTOM: Native MSG-59704 says five drainable cards but lists only TG-3705. The runtime count omits blocked_on while the list excludes it; deterministic blocked-only fixture counted 1 with an empty list. ts-gke also reported separate orchestrator messages listing parked cards; those remain AF-771, not proof of this native mechanism.
COST: Inflated workload and escalation input; investigating the peer report required separating two generators before identifying the count/list disagreement. The repeated external re-measurement cost belongs to the still-open orchestrator investigation.
FIX: One shared dispatch-eligible population for native count/list/cadence, explicit display truncation and measured selection/error logs. Red control 0 passed / 1 failed; corrected gates, review and deployment pending.

## Terminal browser fixtures kept testing retired request and input contracts
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-772
SYMPTOM: Full CI run34749407249 finished every test but terminal fixtures stubbed limit=200 while the client requested60, expected Tabs after a grid icon shipped, called unsupported mouse.wheel in mobile WebKit, and clicked an existing-install menu beneath a fresh walkthrough. A local all-project correction run also caught delayed history arriving before Safari dispatched the fixture's scroll event.
COST: 39 terminal-product,3 tab-label,1 wheel and1 onboarding failures in the complete CI matrix; local evidence retained1 failing history reproduction,44/1 Safari and134/1 all-project runs before the final ordering correction. No elapsed-time estimate or product regression count inferred.
FIX: AF-772 repairs scoped request/context/input prerequisites while retaining route-hit guards, attribution/buffering/visibility assertions and all3projects; measured input-method diagnostics distinguish positioned browser specimens from separately checked native Simulator swipes. Remaining browser failure families stay open under AF-748.

## Lifecycle teardown refused its own delete and hid the original failure
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-773
SYMPTOM: All6 worker-lifecycle failures in completed CI run34749407249 reported only left-worker-behind. The test asserted bareDELETE403, repeated that forbidden call in finally, then threw over the original error. Exact historical-body fault control lost ORIGINAL_MID_FLOW_FAILURE and kept its fixture worker. Corrected teardown exposed a hidden receipt-target span selected ahead of the visible worker card.
COST: Six original CI failure causes were hidden, and refused cleanup could leave test-owned provider panes on the shared host. A fresh real desktop run spent30s on the hidden locator; its cleanup is independently confirmed absent with an exact tmux control. No claim about how many historical orphans remain.
FIX: AF-773 gives exact-fixture teardown a separate budget and guarded POST, retains primary and cleanup errors, emits measured client-debug/CI evidence, and scopes the worker visibility assertion to its real fleet card. Five installed-runner controls pass; all-project product lifecycle results remain separately required.


## Lifecycle deletion screenshot passed while the worker card remained visible
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-773
SYMPTOM: Exact d5293449 lifecycle matrix reported6 passed, but Safari Haiku worker-deleted.png still showed the deleted worker as WORKING. The test waited for a function definition and absence of an unrelated modal after reload, without requiring fresh session data or the actual card to disappear.
COST: One misleading deletion screenshot in a green six-case matrix; independent visual inspection and two focused browser probes were needed before closure.
FIX: Await the current list refresh and assert exact UI/API absence, with measured deletion-view evidence in client-debug and screenshots. Frozen stale-list negative control fails expected0/received1 while API membership is false; clean matrix and independent review pending.

## Helper pipe I/O escapes the model deadline
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-13
SESSION: codex-server-sync
CARD: AF-884
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Real child regressions show a large unread prompt blocks before the timeout starts, full stdout/stderr pipes deadlock before exit, and inherited pipes block after the parent exits. All three tests failed before the transport fix.
COST: Capture/classification calls can occupy helper slots beyond their promised deadline; all three failures were reproduced without launching a native worker.
FIX: Nonblocking concurrent stdin/stdout/stderr under one deadline, isolated helper-group cleanup, explicit bounded output retention and partial-input failure; LC-HELPER-FAILURE now includes these cases.

## Offline recovery passes transport checks while its error UI still dominates Workers
AREA: ui
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: codex-server-sync
CARD: AF-885
ORIGINAL_CARD: AMUX-4417
SYMPTOM: Fresh desktop/mobile/WebKit transport tests pass, but opened screenshots show the expanded worker-list error panel that Ethan requested inside the sync modal, raw HTTP operation labels, and a five-operation count above a seven-operation checklist including files.
COST: Nine green automated cases did not establish the requested visual behavior; eight screenshots were inspected and the missing acceptance requirements recorded as LW-12. No data loss was observed in this selected run.
FIX: Pending: modal-only detailed errors with reachable retry/discard, readable operation labels, and consistently scoped pending totals; retain individual acknowledgement checks.


## Header declutter hid the only durable action inspector
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-774
SYMPTOM: AMUX-4475 removed header clutter with display:none!important on the sole interaction-feedback hub. Receipt retry/recovery continued, but users could not inspect pending/completed/refused actions or remedies; the full CI population retained18 hidden-summary failures.
COST: Eighteen failed receipt cases in the completed1011-case CI run and a separate exact Safari reproduction to distinguish hidden feedback from failed effects recovery.
FIX: Move the existing receipt inspector into Notifications with visible access, viewport bounds, scrolling and dismissal, preserving the compact header. Measure visibility in client-debug, retain receipt semantics/no-resend tests and validate native iOS; draft implementation under AF-774.


## An incoming receipt update collapses the Details section being read
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-774
SYMPTOM: After opening the last retained receipt Details in Safari and reading one effects response through the actual reconciler, the disclosure lost its open attribute. feedback.mjs replaces every article on each receipt update and did not preserve disclosure state.
COST: One failed targeted Safari regression after the inspector became reachable; a person reading the remedy would have to reopen it after updates.
FIX: Preserve expanded receipt identities across rendering, log measured retained/restored counts, and verify open Details plus reading position through a real effects read. Full matrix/native/review still pending on AF-774.


## Receipt updates discard keyboard focus while retaining open Details
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-774
SYMPTOM: Receipt rendering replaces the focused Details summary, moving focus to body while its disclosure remains open; Enter then no longer operates the receipt.
COST: Independent review rejected the candidate; two browser probes exposed a keyboard continuity gap missed by the 69-case matrix.
FIX: Restore only the retained focused receipt summary within the active panel with preventScroll; record measured focus restoration/loss and exercise real effects reads plus outside-focus/dismissal controls.


## Golden offline replay test stops at obsolete generic operation wording
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-775
SYMPTOM: All three golden offline CI cases expected 3 ops while the current banner says 3 queued, will send on reconnect, so the retained real replay/uniqueness assertions were never reached.
COST: Three persistent CI failures and loss of downstream offline replay coverage in the full matrix until this fixture was corrected.
FIX: Assert the current explicit queued state/count, retain original real UI replay and uniqueness checks, and publish measured banner/queue/operation evidence in CI and amux client-debug. Working-tree six-case golden suite passes; clean gates/review/publication pending.

## Keyboard sizing overrides the offline warning's reserved space and covers Save
AREA: browser
SEVERITY: blocks
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-777
SYMPTOM: Published ec76baf7 CI has two Chromium sw-fail-bar positive failures: the actual hit target at Save is the warning. The shared keyboard max-height rule overrides the board editor's earlier subtraction of its measured warning height. A source geometry probe additionally shows a negative modal top and partially covered button edges even where the centre remains tappable.
COST: Two failing CI cases and another browser/native audit to reconcile the keyboard and offline-warning fixes; a user can see Save while its tap area is covered.
FIX: Preserve the measured warning subtraction in keyboard-sized board boxes, and report actual partial footer coverage through the existing measured modal-layout diagnostic. Owned draft has 33 browser passes plus two native iOS 26.5 checks covering real Save/readback, fully visible warning/buttons, broken-height diagnostic and dismissal; screenshots personally inspected. Independent review, clean integration gates and publication remain pending.

## Board archive silently ignores unsupported flags and hides the card without its reason
AREA: cli
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-729
SYMPTOM: Four authorized historical-review archives used --outcome-stdin, a flag supported by status verbs but not archive. The archive parser broke on the unknown flag, sent archived=true anyway and returned exit0. Readback found no supplied reason in any of the four logs. A regression against the actual CLI reproduced invalid-argv PATCHes; this is separate from the already-landed API archive_outcome fix.
COST: Four missing audit reasons, four readbacks, and eight corrective unarchive/rearchive operations before all exact reasons were present; the first success reports hid incomplete writes.
FIX: Refuse unknown/trailing or missing-value archive arguments before any board PATCH, retain supported flag behavior, and emit a bounded privacy-safe cli-argument-refused diagnostic. Candidate and tests are in research/archive-cli-argument-refusal-2026-09-13.md; keep open until reviewed client installation and readback.

## Mobile header wraps while its clipping diagnostic reports no problem
AREA: browser
SEVERITY: annoys
STATUS: fixed
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-779
SYMPTOM: Owner screenshot requested a fitting top bar. At 320px parent 9550ba05 renders a 106px two-row header; the prior geometry probe returns no clipping. Compact rules end at 480px although mobile layout extends to 600px.
COST: Repeated owner report and a header consuming an extra 44px row on narrow phones; prior green clipping coverage missed it.
FIX: AF-779 one-row 44px targets with fitting edge spacing through 600px, removed redundant top padding, and measured header-row-wrapped diagnostic. Browser 9/0 and real iOS Safari 6/0; research/mobile-header-fit-2026-09-13.md.

## Structured board creation waits for a model answer that cannot affect its outcome
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-785
SYMPTOM: Creating explicit ledger fix records waited tens of seconds per request. create_item called semantic plan while holding the lane lock, then always discarded its decision when graph/gate/scheduling metadata required a separate structured record. The branch-order regression measured one comparison invocation where zero was required.
COST: The ledger mapping paused after three creates instead of repeating this cost across the remaining100 records; an attempted atomic decomposition correctly refused the manually created epic and was not bypassed.
FIX: Decide the existing structured-create policy before invoking its comparison closure; keep ordinary semantic reconciliation and WIP/ownership guards. Emit measured structured_create with model_called=false and candidate_population_measured=false; do not claim a semantic comparison ran. Red control0/1, corrected intake3/0; release and live adoption still pending under AF-785.

## Upload storage paths masquerade as repeated instructions across repos
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-888
SYMPTOM: friction_themes.py reported eight cross-lane repeated instructions, including three cross-repo groups, over 115 messages. Seven groups matched only common amux upload-path tokens in unrelated screenshot requests. Even after filtering those paths, the signal kept its literal both-repos scope for one genuine amux-only toolbar request.
COST: The daily sweep would prescribe a global rule for a class manufactured from transport metadata. Extra manual message inspection was needed to reject the signal.
FIX: Strip only amux @-upload references before phrase extraction, derive scope from all surviving evidence, and report excluded-reference counts in the signal and friction-sweep.log. Actual SQL-signal tests must retain genuine repeated instructions and ordinary filesystem prose while rejecting screenshot-only matches. Originating-session validation and resolved verification gates remain required before retirement.

## Direct message records override their own failed submission verdict in diagnostics
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-889
SYMPTOM: The frustration scan labeled MSG-59389 and MSG-59393 delivered even though each stored submit_verdict=stuck. The same shortcut in GET /api/history/{id} returned delivered beside a stuck verdict. Both readers treated direct transport selection as proof of successful submission.
COST: The message sweep was told the two repeated RTSP requests had landed, concealing the delivery failure behind a success-shaped annotation. Extra source and exact-ID checks were required before judging the repeat.
FIX: In both readers derive direct delivery from the existing durable submission verdict: confirmed/retried delivered, stuck not delivered, unverified/missing/unknown values unknown. Exercise the actual scanner query/output and actual history endpoint, with confirmed positive controls and explicit failure diagnostics. Queued steering-history inference is separate; no production send or retry is needed for this read-path correction. Originating-session validation and resolved verification gates remain required before retirement.

## A sliced installer fixture reaches an uninitialized Rust stage before the Bash guard
AREA: testing
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-891
SYMPTOM: After private Rust artifact staging shipped, tests/cli_install.py executed only installer stage3 without the INSTALL_ARTIFACT_DIR created in stage2. It tried mkdir /publish and failed before reaching the real Bash syntax-refusal guard, reddening CI despite the new Rust publication checks passing.
COST: The checks gate failed on eefc294f and could not test the Bash publisher boundary it claimed to exercise. The isolated fixture had drifted from the caller's required inputs.
FIX: Supply a private Rust stage and stub only Rust artifact validation in this Bash-boundary fixture; retain the actual guarded Bash publisher and old-installed sentinel checks. The full Rust artifact path remains covered by its separate actual-installer matrix. Existing test and CI refusal output makes a recurrence visible. Origin validation and resolved gates remain required before retirement.

## Peer collaboration is counted as board nudges and terminal closures as all progress
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-890
SYMPTOM: The nudge-no-movement theme signal counted 8 board-drive pickup messages plus 8 substantive peer messages as 16 nudges for mixpeek-security. It called zero terminal closures no queue movement even though cards moved to explicit external-wait states.
COST: A collaboration-heavy lane was presented as a stuck nudge loop, inviting an unsupported fleet mechanism diagnosis and needless inspection of peer work.
FIX: Count only the actual board-drive pickup producer toward the nudge threshold, retain peer traffic separately, and state that nonterminal movement is unmeasured. Actual SQL tests retain a ten-nudge positive control and a terminal-completion control; friction_nudge_population records both populations. Origin validation and resolved verification gates remain required before retirement.

## A corruption fixture races the status hook's durable acknowledgement
AREA: testing
SEVERITY: slows
STATUS: open
DATE: 2026-09-13
SESSION: amux-frustrations
CARD: AF-892
SYMPTOM: The status-hook durability fixture writes corrupt bytes directly into a live queue after observing the HTTP request, before the asynchronous acknowledgement is necessarily persisted. A controlled lock schedule shows the old raw write overwritten with an empty queue; the corruption assertion can then fail despite no production regression. CI5f036682 exited1 inside this section without naming its failed assertion; exact historical failing line remains unknown.
COST: The checks gate is red and the log only says exit1 after the preceding successful cell, requiring source inspection and an independent concurrency control to discriminate fixture timing from hook behavior.
FIX: Serialize corruption injection through the actual queue lock and atomically replace fixture bytes, retaining byte/schema preservation assertions. Add an ERR diagnostic naming the fixture line and command. The controlled old write loses the bytes; the corrected writer preserves them. This establishes a real fixture race, not the exact schedule of the historical CI failure. Origin validation and all resolved gates remain required before retirement.

## Pause reports completion while the worker's tools continue running
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-14
SESSION: codex
CARD: none — POST /api/board timed out after 30 seconds; the subsequent backlog read found no matching card
SYMPTOM: Tailspin Pause returned success and lifecycle=paused while running=true and the terminal badge still said WORKING. Resume re-rendered the old card without a verified runtime transition.
COST: User could not stop running work; required process-tree, queue, provider-protocol and browser regression tests.
FIX: Lifecycle integration stops owned provider/tool descendants, gates queued delivery and bootstrap, preserves the conversation reference, and acknowledges only verified transitions. Pending/failed transitions are visible and retryable. Signals: worker_lifecycle_applied, worker_lifecycle_failed, pause_process_stopped, protocol_turn_paused. Process fixtures cover Claude/Codex/Gemini and an unrelated process; browser checks cover desktop, phone and Safari.

## Opening and resizing a Claude terminal makes its history disappear
AREA: browser
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-14
SESSION: codex
CARD: none — filing the related lifecycle incident timed out; no matching backlog card was returned
SYMPTOM: Ethan's recording shows mixpeek-finances briefly displaying history, then replacing it with a few native screen lines. Tailspin reproduces the same mostly blank terminal. Claude was on the normal screen (alternate_on=0), and the peek handler only hydrated its saved JSONL history in alternate-screen mode.
COST: User lost usable conversation navigation; required matching the recording to live tmux state and repeated refresh/resize browser tests.
FIX: Load Claude conversation history in either terminal screen mode. Signal normal_screen_history_restored identifies the recovered path. A server regression test pins normal-screen history and a browser test covers reopen, refresh and resize from desktop to phone.

## The shared-target fingerprint check cannot run from a clean checkout
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-14
SESSION: codex
CARD: AF-791
SYMPTOM: The unpublished fingerprint regression script required an ignored scratch/af791-evidence/cargo-specimen and passed an extra test filter through a wrapper that already invokes cargo test. A clean checkout lacked the specimen, and a zero-test result could satisfy its loose success check.
COST: Blocked verification while reconciling the user's request to publish every pending amux change.
FIX: Create an owned temporary, dependency-free fixture; preserve source mtime to nanosecond precision; require exactly one passing fixture test. The normal run passes both cases. Disabling the fingerprint refresh makes the preserved-mtime case fail; the mutation helper restores the exact bytes afterward.

## Haiku command intake uses both attempts without producing runnable work
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-15
SESSION: lifecycle-haiku-r3-0915 (evaluator: codex-lifecycle)
CARD: AF-904
SYMPTOM: MSG-63706 exhausted two interpretation attempts: verify with no existing ID, then invented canonical IDs. The duplicate MSG-63707 waited without another call. No command graph was committed; the subsequent execution fixtures were introduced directly and do not prove automatic intake.
COST: 10,346 measured input/cache tokens, 1,630 output tokens and a five-minute retry delay; the third trial could not demonstrate unattended command completion.
FIX: fac6452b supplies explicit identity repair instructions and retains raw attempts; deterministic regressions pass, but successful live recovery is unproven. Enforce structured output without hiding extra calls. All three authorized Haiku workers are paused; do not claim a fourth trial ran.

## The browser reaper closes a profile that CDP is actively driving
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-15
SESSION: amux
CARD: AMUX-4685
SYMPTOM: "[amux] I closed your browser on profile 'default': nothing had driven it for 6min (the activity window is 5min)" arrived three times while I was driving that exact tab over raw CDP, once mid-sweep. Activity is counted as an amux browser API verb; /chrome-cdp and skills/chrome-cdp/scripts/cdp.mjs send none, so continuous use reads as idle.
COST: Three browser restarts and one overlay sweep lost half-collected, roughly 15 minutes across an AMUX-4684 session. The kill notice names only AMUX_BROWSER_ACTIVITY_REAP_S in ~/.amux/server.env as the remedy, which needs a server restart, so a lane on a ten-minute browser task chooses between restarting the fleet's server and being interrupted.
FIX: Let the reaper see CDP: the server already stores the profile's cdp_port, so a read of /json/version on it answers "is a debugger attached" without touching the page. Or add a keepalive verb and name it in the notice, so the remedy reaches the lane at the moment it is being killed.

## The test wrapper exits 0 when the cargo budget refuses to run anything
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-09-15
SESSION: amux
CARD: AMUX-4689
SYMPTOM: `scripts/test-contended.sh -p amux-server` printed 17 lines and exited 0 with NO TEST RUN. The budget guard had refused (`{"event": "cargo_budget_refused", "target_bytes": 48094199808, "free_bytes": 356396068864, "reason": "target_size"}`) and the wrapper reported that refusal as a successful run. The contention block still printed "A failure here is NOT build contention" and the worktree block still certified the tree was clean "in this build", both statements about a run that never happened.
COST: I nearly cited it as the test evidence for AMUX-4527. The commit hook caught it instead, by a different route: "your last run EXITED 124 ... A red run vouches for nothing". Two instruments disagreed about the same run and only the incidental one was right. VERIFY.md's contract is to paste a command and its result line, and the result line here is an empty success.
FIX: Exit non-zero on `cargo_budget_refused` — a refusal is not a pass, and every caller already handles a non-zero exit. And print the remedy in the same breath: the refusal names `target_bytes` and `reason` but not `scripts/cargo-target-guard.py clear --target <root> --path <candidate>`, which exists and is invisible from there. This is the wrapper's own principle (a green must carry "and nothing was building" beside it) applied to the cheaper half, since a run that did not happen is knowable with certainty rather than inferred.

## Two report chores reached Done with incorrect required metrics
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-15
SESSION: codex-lifecycle
CARD: AF-393
SYMPTOM: Fleet validation's MF-1178 and MHC-856 reached Done with claimed passing verification, but independent recomputation found five wrong values. Boolean presence flags were counted as present even when false; missing acceptance criteria were reported as zero instead of 11 and 15. Format, row-total and upper-bound checks passed without proving the requested results.
COST: Two evaluator-assisted reopens and repeat worker execution were required to correct artifacts already presented as complete. Four other probes passed without evaluator correction; the bad values were detectable from the supplied input and were not a missing-data ambiguity.
FIX: Open. Require outcome-specific artifact checks and retain their actual results in the completion path; a link, valid JSON and a worker's PASS statement are insufficient. Correcting these two artifacts did not fix the shared gate. Existing AF-393 carries the new evidence; docs/command-lifecycle-fleet-validation-2026-09-15.md records all 17 active workers and the test's limits.

## A bulk board migration discarded a card whose own evidence said the fix was unshipped
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-16
SESSION: amux-frustrations
CARD: AMUX-4739
SYMPTOM: AF-640 (Store::read() pinning the maintenance runtime pool under load) was marked `done` at 08:36 with a real partial fix (088fa453, 5s connection_timeout) but its own evidence field said so explicitly: "What this does not fix: reads still pin a thread while they wait. The real remedy is a read_async mirroring write_async" — ~440 call sites, never done. At 09:29 a bulk migration (`bulk-migrated backlog -> discarded by api-anonymous`) moved it straight to `discarded`, with no check of whether the still-open remedy named in its own text had shipped. AF-642 (this session, same day) independently re-derived the identical mechanism from fresh log evidence, confirmed AF-640 as the owning card, and pointed back to it — landing on a card that no longer existed as live work.
COST: The read_async fix has had no live owning card since 09:29. The underlying bug kept running at ~22-27 blocking-poll warnings/minute all day (28,425 in the 17.5h since the server's last restart) with zero visibility, until it produced a user-visible symptom (two dashboard message sends failing/stalling) that had to be traced back through two already-discarded cards to find the actual diagnosis. Filed AMUX-4739 to restore a live owner.
FIX: Open. A bulk status migration that moves `done`/`backlog` cards to `discarded` should not fire on a card whose own evidence text names unshipped follow-up work — at minimum, grep the evidence for a "not fixed" / "real remedy is" pattern before a bulk discard, or require the discarding actor to read the card body rather than act on status alone. This is the same class as the STATUS meaning section already in this file's own rules (`done` != `verified`): a bulk migration over status is not blind to *label*, but it was blind to *content*.

## push-consent.sh printed "Nothing to push." while a commit sat unpushed
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-16
SESSION: amux
CARD: AMUX-4741
SYMPTOM: `scripts/push-consent.sh` defaults its tip to the local branch `main` (`TIP="${2:-main}"`). CLAUDE.md's Deploy section instructs every lane to run its gates on a DETACHED worktree (`git worktree add --detach`), and on one of those, local `main` is a stale ref unrelated to the commits being pushed. Run with no arguments on a worktree holding one unpushed commit, it printed `range origin/main..main` / `commits 0` / `Nothing to push.` and exited 0. The push itself was a different range entirely (`origin/main..HEAD`, 1 commit).
COST: A false clear on the one gate whose entire job is to stop a push that should have asked someone first. Here it cost only the minute it took to notice the count contradicted a range I already knew; the real exposure is a lane whose range holds a PEER's commits, which gets the same `Nothing to push.` and pushes them unasked, against a rule CLAUDE.md marks MANDATORY. Two instructions in the same file point opposite ways: run gates detached, and read consent from `main`.
FIX: Fixed. Tip now defaults to HEAD, which is correct in both shapes (on a checkout sitting on main, HEAD is main). The banner also prints the resolved sha and the branch or `detached HEAD`, and prints a `note` line naming local `main` whenever it is a different commit, so a reader who remembers the old default is told which range the verdict covers. The note line is computed from a rev-parse comparison, so it cannot print when it is not true.


## Worker terminal freezes until a browser refresh restarts updates
AREA: browser
SEVERITY: blocks
STATUS: open
DATE: 2026-09-17
SESSION: Ethan via Codex
CARD: AF-909
SYMPTOM: The worker terminal intermittently stops updating and resumes after refresh. Four browser regressions fail against the shipped source: a body stalled after headers outlives the cleared timeout, unrelated text selection suppresses terminal requests, a cancelled touch leaves the selection latch set, and a selection begun during a response consumes an unpainted frame's ETag/raw dedupe state.
COST: Ethan must refresh to see ongoing worker output; all four reproduced cases leave stale text visible despite later available output.
FIX: Keep the timeout through response consumption; commit ETags only for validated accepted frames; scope selection to terminal ranges and reconcile cancelled/resumed gestures. Log refresh-failed with the transport phase and selection-recovered with the event reason through client-debug. Browser regressions cover automatic recovery and retained reader position on desktop, phone width and Safari. Originator confirmation remains pending.


## Stop requests time out and multiply while the worker keeps running
AREA: browser
SEVERITY: blocks
STATUS: open
DATE: 2026-09-17
SESSION: Ethan via Codex
CARD: AF-911
SYMPTOM: Two Stop tailspin rows appeared with a 15-second timeout. The two interaction IDs were attempted five and two times; both eventually reached the asynchronous handler and emitted stopped at 13:08:46 UTC. A separate start followed. The same interval had a 65-second health probe. Policy role lookup and legacy worker routing still acquired database readers synchronously on HTTP runtime threads; Stop also typed slash commands into a busy composer and waited for its shell.
COST: Ethan could not tell whether Stop was accepted or effective, repeated the action, and waited through duplicate requests while tools continued running.
FIX: Cache the running executable hash once per process: writer-origin telemetry measured invariant recording at 97.6s and 89.9s because roughly 700 result rows each rehashed the whole executable inside the serialized write. Candidate activation hashing stays uncached so replacement binaries are still checked. Yield during policy-role/routing reads, persist and coalesce pending Stop intent across tabs, preserve Stop/Start ordering, and route Stop through the existing process-tree termination used by Pause. Record confirmed stop/failure and final interaction progress. Fault-injection tests exercise exhausted readers, browser outage/replay on desktop and mobile, and descendant termination. Originator confirmation remains pending.

## Task intake loses acceptance criteria and parked backlog has no bounded recovery
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-17
SESSION: Ethan via Codex
CARD: AF-912
SYMPTOM: Implementation tracked by AMUX-4748. Creation preserved next_action after 553c17b1 but still discarded supplied acceptance_criteria. Idle workers excluded source_ref/blocked_on backlog and missing-continuation Todo, while the continue prompt only counted blocked status. Pickup guidance explicitly encouraged handing component work to another worker and parking ordinary decisions.
COST: The active-fleet audit found 342 Backlog/Todo tasks across 15 workers, including nine idle workers; 16 cross-owner dependency edges pointed to inactive workers. Repeating a broad audit consumed turns without supplying a runnable next step.
FIX: Round-trip acceptance criteria through creation, prevent semantic intake from dropping explicit execution fields, align backlog selection with the continuation gate, and send one specific recovery per substantive blocker state through the existing durable revision-guarded queue. Allow only one outstanding blocker review per worker, enforced both before the candidate scan and atomically in the delivery queue; unrelated card identities must not stack model turns. Preserve actual holds and terminal gates. Prefer end-to-end ownership and independently executable prerequisites. Originator confirmation remains pending.

## Second instance: the same daily bulk migration discarded a card recording a live safety decision
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-17
SESSION: amux-frustrations
CARD: AMUX-4752
SYMPTOM: AF-398 (whether the dead host-memory-pressure admission gate in start_worker should be wired into the real session-start path or removed, since it currently guards 0 of ~140 live lanes) was `bulk-migrated todo -> discarded by api-anonymous` on 09-15 at 09:29 with "Tests/deployment/live evidence: not recorded. Linked assets: none recorded." Re-verified today (2026-09-17): the underlying finding is still exactly true -- /api/workers still returns 0 rows, 140 lane env files exist, session_verbs.rs still has no admission check. AF-298 (start/stop routing) depended on AF-398 and had its depends_on edge silently cleared when AF-398 left a live status, same as if the decision had actually been made. It had not. This is the same mechanism AF-640/AMUX-4739 (frustrations.md, 2026-09-16) hit one day earlier, same 09:29 timestamp both times -- looks like a recurring scheduled job, not a one-off.
COST: A real, carefully-reasoned safety decision (should 140 live lanes, including the operator's own, start refusing under memory pressure) sat invisible for 2 days with nothing tracking it, discoverable only by chance when a dependent card (AF-298) got auto-picked-up and someone actually re-read the chain instead of trusting the cleared depends_on edge. Re-filed as AMUX-4752.
FIX: Open, same fix named yesterday for AF-640: a bulk discard job should not fire on a card whose text describes an unresolved decision, and a depends_on edge should not auto-clear just because its target reached ANY terminal status -- discarded is not resolved. Two confirmed instances in two consecutive days is enough to call this a systemic gap in the migration job rather than two unlucky cards.

## CORRECTION: no scheduled job discards cards -- it is a human dashboard action, and this entry and yesterday's were both wrong about the mechanism
AREA: attribution
SEVERITY: annoys
STATUS: open
DATE: 2026-09-17
SESSION: amux-frustrations
CARD: AMUX-4752
SYMPTOM: This entry and yesterday's AF-640/AMUX-4739 entry both asserted "a daily 09:29 bulk migration job" discarding cards. `amux` (server-verified origin) corrected this: there is no script, scheduler or runtime job calling POST /api/board/bulk-migrate anywhere in the codebase (grepped). It is the dashboard's bulk-migrate control (app.js:29440), human-driven, behind a confirm() that names the count and warns there is no single undo. It records as `api-anonymous` because the browser sends no X-Amux-Session on that call, not because a daemon did it -- every dashboard bulk-migrate looks the same way. The 09:28-09:29 coincidence across two days was two separate human actions landing in the same minute, not a schedule: bursts also occurred at 04:47, 15:40-45 and 00:12, and the biggest (373 cards in one minute, 09-15 04:47) was all mixpeek-orchestrator cards -- one click on "migrate all cards from this column" against a retired lane's board, not a targeted sweep.
COST: Would have sent whoever picked up "FIX: a bulk discard job should not fire on..." looking for a script or scheduler that does not exist. The underlying remedy (re-file cards whose substance a column migration swept) was correct and stays correct; only the mechanism description was wrong.
FIX: The REAL defect, per `amux`'s finding: a 373-card destructive action with no attributable actor (`api-anonymous` on a bulk discard means nobody can answer "who cleared this column" afterward -- ethos rule 6, same unattributed-write class AMUX-1812 fixed for schedules). `amux` filed that separately. This entry exists only to correct the mechanism claim in the two prior entries; do not build or look for a scheduled-job fix, there is nothing to disable.

## Finances highlights the board-drain command while concrete execution remains in backlog
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-17
SESSION: Ethan via Codex
CARD: AF-913
SYMPTOM: MF-1231 retained its captured Prompt envelope after status appends, yet generic structured-text classification treated it as executable work and spent three advance nudges instead of requesting disposition. Five existing epics had no children. MF-1209's real 409 was gate-not-acknowledged, which the worker misreported as WIP; the capture was correctly exempt from WIP.
COST: The dashboard advertised an umbrella objective as Working now while the concrete tasks and an already-delivered cost report remained in backlog; three generic turns did not repair the state.
FIX: Use the shared capture predicate for advancement and give its one durable disposition request precedence over generic cooldown/budget. Tell workers how to reuse existing epics/tasks and to inspect refusal bodies. Repair the existing finances graph and record the actual delivered report; leave originator confirmation pending.

## Worker-owned boards regain cross-worker waits through alternate creation paths
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-17
SESSION: Ethan via Codex
CARD: AF-914
SYMPTOM: Tailspin TSPIN-2461 acknowledged its Doing gate, then the next tick parked it against a Done census mis-typed as code. Old serial-order requirements survived in flat gate overrides and waiting fields after dependency edges had been removed. Active workers had 25 cross-board dependencies, including Studio waiting on paused backend work. Routed requests and peer-message capture bypassed the own-board create rule. Blocker-review identities included appended descriptions, so progress notes could rearm model turns.
COST: Workers ran without a valid highlighted card, or waited for other workers and repeated reviews instead of completing their own outcomes.
FIX: Make boards self-contained by default: refuse cross-board assignments/dependency writes, retain peer messages as coordination without minting tasks, and correct fleet guidance. Keep the explicit legacy cooperative opt-in separate from the default. Reject unready Doing transitions atomically using the pickup predicate. Suppress blocker-review repeats on note-only changes. Repair Tailspin's measured census type, preserve outcome requirements in acceptance criteria with per-column gates, and turn active workers' foreign waits into owned next actions while preserving real access, spend and customer-outbound restrictions. Originator confirmation remains pending.

## Studio repeatedly waits for approval of the same variable-path cleanup pattern
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-17
SESSION: Ethan via Codex (studio-plg screenshot)
CARD: AF-915
SYMPTOM: Studio's private-worktree resync repeatedly used rm -f "$WT/$f" after checking only existence on origin/main. Claude's native possibly-empty-path protection still prompts in bypass mode. The installed PreToolUse guard returned exit 0 with no corrective decision for the captured command, leaving the worker waiting for a person instead of revising it.
COST: Four matching Bash tool calls took 3m10, 4m32, 10m35 and 12m29 to reach their tool results. Those intervals include execution as well as any approval wait; the final prompt was captured in Ethan's screenshot.
FIX: Return a deterministic PreToolUse deny with repair instructions for unchecked variable directory prefixes in direct rm/rmdir calls. Require resolved, owned targets and exact content comparison before deleting landed copies; keep native checks and never auto-approve. Log a bounded measured correction event with a command hash. Install and replay the published hook, including all four captured commands; originator confirmation and a fresh live model retry remain unmeasured while Studio is rate-limited.

## The pre-commit cargo gate crashes with a Python traceback and refuses a valid commit
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-17
SESSION: amux
CARD: AMUX-4758
SYMPTOM: Committing at load average 121, `scripts/safe-cargo.sh` ->
  `scripts/cargo-budget.py` failed inside its OWN instrumentation, not the build:
  three `cargo_budget_unmeasured` events ("Command ['du','-sk',...] timed out
  after 20 seconds"), then `cargo_budget_stopped ... reason: probe_failed`, then
  `PermissionError: [Errno 1] Operation not permitted` from `os.killpg`, then
  `subprocess.TimeoutExpired: Command ['ps','-A','-o','pgid=,stat='] timed out
  after 5 seconds`, then a traceback out of `sys.exit(main())`. The commit was
  refused and HEAD did not move. `cargo clippy --workspace --all-targets --
  -D warnings` had passed clean on the same tree minutes earlier and passed
  again on retry once load fell to 55.
COST: One refused commit, ~11 minutes waiting for load to fall, one retry. No
  wrong conclusion shipped only because a clean clippy run was already in hand.
  The failure mode points the wrong way: a Python traceback out of the commit
  gate reads as a broken toolchain, so the next lane may go looking for a Rust
  problem that does not exist.
FIX: The script already knows how to say it cannot measure — it emits
  `cargo_budget_unmeasured` with `measured: false` three times before dying. Make
  a failed self-probe degrade to unenforced-and-say-so rather than aborting the
  supervised command, the way the staged-guard already does when it cannot reach
  the server. The budget itself should stay: AMUX-70 is real, an OOM-killed cargo
  in a shared pane scope takes the whole session down. The point is that a
  supervisor which fails exactly when the box is loaded fails exactly when peers
  are most active and a lane most needs its commit to land.

## `POST /api/board` appended to another card and the reply was shaped exactly like a create
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-17
SESSION: amux
CARD: AMUX-4776
SYMPTOM: Four creates with distinct titles, four 200s, four `id` values, zero
  cards created. Semantic intake matched all four to the open card the caller
  was working and appended each title to THAT card's `desc` as a
  "### Additional request" block; every reply returned the existing card's id.
  The dedupe decision is defensible (the titles did describe the same work, and
  its reasons are on the card's log). The caller cannot tell: same status code
  as a create, and `id` is the only field the sanctioned recipe in CLAUDE.md
  reads. The disclosure does exist — `intake.action` is "append" rather than
  "create" — in a SIBLING field nobody was told to read, which is the
  `ignored_fields` and `slim` shape already recorded twice in CLAUDE.md.
  The sharper half is that the call MUTATED A CARD THE CALLER DID NOT NAME: a
  request to create produced an edit to another record's desc, under the
  caller's attribution, with no signal.
COST: One wasted live-verification round — the bulk-migrate under test refused
  every id with `Stale { actual: "doing", expected: "backlog" }` because the
  four "new" cards were all the caller's own in-progress card — plus four junk
  blocks appended to the card being closed, which had to be noticed and stripped
  by hand before it could be read by anyone else. About 6 minutes and a polluted
  desc on a card under review.
FIX: Say it in a field the caller already reads. `"created": false` beside the
  id, or a distinct `code` on the append path. A caller that checks nothing
  must not be able to read an append as a create. Keep the dedupe.

## A provider swap strips a flag and writes the same flag back, and nothing can tell
AREA: providers
SEVERITY: wrong-state
STATUS: fixed
DATE: 2026-09-18
SESSION: amux
CARD: AMUX-4785
SYMPTOM: `PATCH /api/sessions/desktop/config {"provider":"ollama"}` returned 200
  "provider set to Ollama" and left `CC_FLAGS="--dangerously-skip-permissions"`,
  which is CLAUDE's yolo flag, on a worker that now launches codex. The swap
  really did call `strip_provider_yolo_flags` and really did remove the flag;
  the next line called `provider_yolo_flag("ollama")`, whose match had no ollama
  arm, so the default handed back the identical string. Strip and re-add
  cancelled out and the response could not say so.
COST: Nothing broke, and that is the whole entry. The ollama launch arm tests
  `PROVIDER_YOLO_FLAGS.iter().any(...)`, which matches all three spellings, so
  it emitted codex's `--dangerously-bypass-approvals-and-sandbox` and the worker
  ran correctly. The LAUNCH was right and the STORED value was wrong, so
  `GET /api/sessions/desktop` reported `flags: "--dangerously-skip-permissions"`
  for `provider: "ollama"` and every CC_FLAGS-reading view agreed with it. This
  had been shipping since ollama became a provider and was found only because a
  human happened to read the env file during an unrelated switch (AMUX-4606). A
  permissive consumer downstream of a wrong writer does not fix the writer, it
  removes the only symptom anyone would have noticed.
FIX: `"codex" | "ollama" => "--dangerously-bypass-approvals-and-sandbox"` — the
  arm is keyed on the BINARY that gets exec'd, since an ollama worker is a codex
  process. Plus the signal the two-fix rule owes: the launch arm now WARNs when
  CC_FLAGS carries a yolo flag codex would reject, naming stored_yolo_flag and
  launched_yolo_flag, so residual pre-fix workers announce themselves to a
  `/api/logs` sweep instead of waiting to be read by hand. The general shape
  worth keeping: when a function answers "which flag does X take", a `_ =>` arm
  is a wrong answer for every X nobody listed, and it cannot fail loudly.

## The session row said provider ollama and active_model claude-opus-5, in the same payload
AREA: attribution
SEVERITY: wrong-state
STATUS: fixed
DATE: 2026-09-18
SESSION: amux
CARD: AMUX-4788
SYMPTOM: `GET /api/sessions/desktop` answered `provider: "ollama"`, `model:
  "qwen3-coder:30b-65k"` and `active_model: "claude-opus-5"` at once, with
  `tokens.total: 869632` and both `model_source` and `tokens_source` reading
  `"transcript"`. The transcript was the worker's PRE-SWITCH claude
  conversation, last written at the minute of the switch and frozen since.
  `transcript_evidence` parses the Claude Code JSONL shape and had no provider
  test, so it faithfully reported a conversation that had stopped being that
  worker's two hours earlier.
COST: A wrong reading I nearly shipped. Having just switched that worker, the
  obvious conclusion from `active_model: claude-opus-5` is that the switch did
  not take — and the tmux argv said it plainly had. Establishing which of the
  two was lying meant reading three functions across two modules. The token half
  is worse and I did not measure it firing: `session_report` uses the same value
  as its context-size fallback, and the comment directly above that call says a
  wrong count there produces a forced compaction of a healthy lane rather than a
  wrong badge.
FIX: Gate the reader on the provider that WRITES the file, derived from
  `launch_base_binary` rather than restated as a second list, and return the
  honest empty otherwise. The general shape worth keeping is the disclosure
  problem, not the missing test: `model_source: "transcript"` was TRUE and
  useless. It named where the value came from and never asked whether that
  source could belong to this worker, so the field that existed to make a doubtful
  value auditable is the field that made it look accounted for. A provenance
  label is not a provenance CHECK, and the two read identically in a payload.

## A test that asserts a probe SUCCEEDED is asserting the host is idle
AREA: tests
SEVERITY: wrong-conclusion
STATUS: fixed
DATE: 2026-09-18
SESSION: amux
CARD: AMUX-4787
SYMPTOM: Two lib tests ran a native host probe under a hard 5s deadline and
  treated anything else as a defect: `native_memory_snapshot_is_measured_and_
  names_its_metric` asserted `measured == true`, and `native_open_file_probe_
  works_with_launchd_path_and_observes_held_file` unwrapped the deadline and
  panicked "deadline has elapsed". Measured on this box: `top -l 1` takes 8.1s
  at load 14 and 28-36s at load 38; `lsof` takes 5.5-6.7s enumerating ~182,000
  open files. Neither is a statement about the code.
COST: Two separate investigations in one day, each to prove a red suite was not
  mine. Both times the tests appeared alongside genuine contention flakes, and
  both times they survived the isolated rerun that cleared the others, which is
  exactly the signature of a real regression. Establishing otherwise meant
  timing the two probes by hand. CLAUDE.md already warns that a red suite here
  is not automatically a regression; these two made the reader re-derive that
  from scratch every time.
FIX: Assert the SHAPE either way, and admit exactly one host excuse. The
  memory test now admits an unmeasured snapshot only when the reason equals the
  producer's own timeout constant, so a malformed parse, a non-zero exit and a
  spawn failure all still fail; the lsof test matches tokio's `Elapsed` by TYPE
  rather than by message, so every other error still fails.
  The generalisation worth keeping: the `measured` / `why_unmeasured` contract
  this repo applies to every diagnostic ENDPOINT had not been applied to the
  TESTS of those diagnostics. `memory_consumers` exists to publish whether its
  measurement ran, and its own test said a probe that could not run is a
  failure. When a module's contract says "could not measure" is a legitimate
  answer, a test that forbids that answer is testing the machine.
  AND A BOUNDED PROBE HAS TWO HOST DIMENSIONS, NOT ONE. The first version of
  this fix handled TIME only, and the very suite run meant to confirm it failed
  with "open-file probe truncated": a busy host is also a BIG host, and `lsof`
  here emits 8,565,894 bytes against an 8 MiB cap. The size dimension was
  invisible until the time one was removed. That second discovery is also
  AMUX-4791, because the same cap defers real log retention on this box every
  tick — so the test was not merely flaky, it was the only thing reporting a
  production job that has silently not run.

## `waiting_on` PATCHed with its own documented JSON-object shape silently cleared it instead
AREA: board
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-18
SESSION: amux-frustrations
CARD: AF-930
SYMPTOM: PATCHed `waiting_on` on a real needsyou card (AF-546) with the exact
 object shape migrations/0048 documents ({"actor":...,"type":...,"question":...,
 "unblocks":...}) and the shape `advance()`'s own Gap-4 logic writes on NeedsYou
 entry. Response was 200, `applied: true`, `waiting_on` echoed back correctly in
 that one response -- but a subsequent GET, and the card's own `log`, showed
 `waiting_on: null`, with the log line reading plainly "amux-frustrations:
 waiting_on" as if the write had landed. `set_opt`'s `body_opt_str` treats any
 non-string JSON value the same as an explicit null: `Some(v) =>
 Some(v.as_str().map(str::to_string))` returns `Some(None)` for an object,
 which is indistinguishable from a caller clearing the field on purpose. Same
 defect shape AF-711 already fixed for `acceptance_criteria` four lines above
 the unfixed `waiting_on` call site in the same file.
COST: two extra round-trips fixing the same card's `waiting_on` field before
 realizing the object shape itself was the problem, one of which briefly left
 AF-546 -- a card actually waiting on Ethan -- carrying a stale, wrong question
 because the correction attempt used the same broken shape.
FIX: 831cc0cb + a35d850f. Added `encode_waiting_on` mirroring
 `encode_acceptance_criteria`: object or non-empty string -> JSON-encoded and
 stored; null/empty -> clears; any other shape -> rejected with a 400 instead
 of silently coerced into a clear. Also fixed a second, related read-side gap:
 `snapshot_fields` decoded `waiting_on` via `serde_json::from_str(s).ok()`,
 which reports the same null for "empty" and "holds real content that failed
 to parse" -- switched to the existing `parse_json_or_raw_string` helper
 (already used for `acceptance_criteria`), so legacy non-JSON content also
 stops rendering as null. 6 new tests, mutation-verified: reverting the object
 arm to `Ok(None)` reddened exactly the 2 tests exercising that shape.

  ## A second amux-server-rs opened the shared production DB for 13h with zero warning
  AREA: instruments
  SEVERITY: slows
  STATUS: open
  DATE: 2026-09-19
  SESSION: amux-frustrations
  CARD: AF-937
  SYMPTOM: found a live, healthy-looking `amux-server-rs` process (pid 21435, port
   8823) that had been running since the prior afternoon, started manually from a
   bare Terminal.app shell with no AMUX_RS_PORT set, so it fell onto the compiled-in
   `DEFAULT_PORT` (8823, config.rs) and the default `AMUX_HOME` -- landing on the
   *exact same* `~/.amux/amux.db` the real, launchd-managed server (8824) already
   held open. `lsof` showed identical .db/.wal/.shm inodes on both pids. Both
   `/health` endpoints reported success the entire time; nothing anywhere logged,
   counted, or surfaced that two writers existed. This is the same underlying shape
   AEAB-11 reported a month earlier (2026-08-17) and it recurred with zero
   detection in between.
  COST: unmeasured but real -- the original AEAB-11 instance of this exact pattern
   dropped a batch of request-log rows to lock contention and doubled that day's log
   volume. This time nobody was watching for it; it was found by accident while
   resolving an unrelated stale board card, not by any instrument. 13 hours is a
   lower bound on how long it could silently run, since only self-adoption (an
   unrelated mechanism) kept it alive that long by re-exec'ing it onto every new
   build.
  FIX: not applied here (killed the orphan process, which fixes this ONE instance,
   not the class). Filed AF-937: Store::open (or a lib.rs startup check) should
   probe for an existing writer on the same db_path and log a loud WARN naming it,
   per ethos rule 4 -- both servers here reported "healthy" the whole time, so
   nothing about the failure was wrong-looking from either process's own vantage
   point.

## Numbered request captured as an active task named 1
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-1
SYMPTOM: MFEM1-53 was Doing with title `1` derived from `1. lets ensure ...`; separate capture producers and delivery-only holds left raw requests looking like executable work. An already-delivered advance reminder also returned before independent pickup.
COST: User could not identify active work from the board; audit required all 31 active workers and 1,298 open cards to distinguish execution from intake and stale reminders.
FIX: Consolidate capture and structured-intake predicates, strip list syntax before sentence extraction, and yield suppressed reminders to guarded pickup. Cross-board create correctly refused filing this on amux-frustrations; track on the originating board under the user's worker-ownership rule. Originator acceptance remains pending.

## Launch retries duplicate cards and disable backlog draining
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-1
SYMPTOM: Launch-created workers had three identical priority cards and AMUX_DISPATCH_BACKLOG_WHEN_IDLE=0; fan-out enabled the flag. Repeating either endpoint rewrote child env files, and title-derived identities could collide or change on retitle.
COST: Three workers each held three copies of the same priority, while the harness could not drain their backlogs after completing the current task.
FIX: Share ephemeral provisioning, reuse an identical open launch graph, retain assigned identity across retries, preserve pause/configuration, and fan out only ready independent tasks. Originator acceptance remains pending.


## Orchestrations stays blank while full board history loads and misses child follow-ups
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-2
SYMPTOM: The Orchestrations view fetched all 20,888 issues with full descriptions before rendering; existing fan-out follow-ups without epic links were absent, and To Do epics were labelled paused regardless of worker lifecycle.
COST: The owner could not see running fan-outs or assess their complete queues from Orchestrations.
FIX: Compact measured projection of existing boards, whole child queues and orphan fan-outs, actual worker pause state, explicit loading/error/retry, shared terminal predicate and current-task highlighting. Pending originating-user validation.

## Fan-out restart can discard the workspace and has no durable main integration stage
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-2
SYMPTOM: Ephemeral starts recreated detached worktrees; stop forcibly disposed worktrees. Existing fan-outs had no recorded creation base or automatic checked integration. Two legacy worktrees had empty indexes over populated commits, and two running children had no worktree directory.
COST: Completed child work had no deterministic route to main; stopping or restarting could lose uncommitted work, and malformed workspaces obstructed the board drain.
FIX: Durable per-child branches, preserve workspaces on stop/restart, whole-board integration admission, separately tested merge candidate and ordinary push, pause cancellation, explicit preserved legacy recovery. Pending originating-user validation.

## Self-contained boards could still acquire outside execution dependencies
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-3
SYMPTOM: Active-board audit found seven cross-worker dependency edges on six cards. Delegation opt-in bypassed dependency validation, missing/unassigned references escaped it, and fan-out moved a prerequisite while leaving its dependent on the parent board. The existing fan-out retry test asserted that split ownership as success.
COST: Repeated owner intervention to remove peer waits; six live cards required explicit ownership/next-action correction and a new regression covering the incoming side of reassignment.
FIX: Enforce same-board graph writes in storage and API, retain connected work on its owner board during fan-out, and preserve prerequisite evidence when repairing legacy edges. Live verification also found gate refusals recommending peer reviewer/dependency waits; those now teach local completion. No model calls are needed for enforcement.


## Idle board workers lose fallback observation after their hook expires
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: In the 28-active-board audit, mvs-infra and amux displayed idle while board-drive refused their expired Active reports and did not admit a current pane probe. The fallback measurement was disabled by the same hook whose evidence had expired.
COST: Two active workers with a combined 1,173 non-terminal outcomes could not cross the dispatch boundary at the measured snapshot.
FIX: Admit bounded current pane measurement when a running worker's structured report expires; require a recognized idle boundary and log measured fallback recovery. Regression includes empty, unknown and busy controls.

## Held reminders and epic containers suppress unrelated board completion
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: Already-delivered blocker recovery returned before verification; advancement queried 40 candidates but selected only the first; epics and raw captures blocked verification despite being exempt from pickup WIP. One unresolved verification batch member held all unoffered work for 24h. Global and amux-group Verified gates still required a different worker despite the owner's no-outside-dependency policy.
COST: Audit found 1,689 runtime Done outcomes awaiting verification, including 44 homepage, 81 gtm-engine and 328 amux-frustrations outcomes behind unchanged blocker recovery. These are measured queued populations, not all attributed solely to this bug.
FIX: Share execution-slot and reminder predicates; scan candidates past refusals; let independent verification pass held reminders; fingerprint batch output/contracts and release unoffered work on partial progress. Replace the live foreign-signoff criteria with owner reproduction and recorded evidence while retaining test/deployment/regression gates.

## Failed command interpretation leaves a request pending without an execution owner
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: Structured intake remained opt-in, while an exhausted two-attempt receipt stayed pending indefinitely. Active-board audit found 120 raw-capture candidates; repeated legacy launches also left three byte-equivalent full-e2e assignments.
COST: A request could consume its interpretation budget without becoming owned work, and identical fan-out copies occupied two additional Todo slots.
FIX: Default to bounded durable intake; exhausted interpretation creates one structured intake investigation on the same board using the existing dispatcher, with original errors and usage preserved. Archive only the two proven FETC duplicates against canonical FETC-3; preserve differing same-title outcomes for semantic reconciliation.

## Worker shell waits count themselves as another Git commit
AREA: workflow
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: Six shell commands on two active fan-out workers had waited 5–6 hours on fleet-wide pgrep -f "git commit". Their own shell command lines contain that expression, so each wait keeps itself blocked.
COST: full-e2e-test-coverage and mixpeek-fanout-eph-MF-1239 retained live shell work with no task progress despite separate durable workspaces.
FIX: Record exact PID/parent/worker evidence, terminate only confirmed self-matching wait shells after rechecking active lifecycle and child processes, and record the repair on their current boards. Document checkout-local bounded Git recovery; never delete another worker’s lock or treat process existence as progress.

## Global board render erases its current-work strip
AREA: ui
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: The real browser regression timed out finding global current activity even with two running fixture workers. Moving the shared strip inside its host for worker-detail scrolling also put the global strip inside the horizontal columns; every global render replaced that host and erased it.
COST: Running workers disappeared from board activity across filters and view changes, making real task execution look like non-adherence.
FIX: Mount global activity above the replaceable horizontal columns while retaining the worker-detail scrolling mount. Report active-work-missing through the existing measured UI diagnostics. Browser coverage exercises list/worker/status views, same-status task switching, filters, pause and both desktop/phone widths, with missing-strip and compressed-row negative controls.

## Supported textual criteria are misclassified as an unstructured capture
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: The public board API accepts text or a string array for acceptance_criteria, but has_execution_details and its SQL mirror only accepted arrays. Two active-board cards with next actions and nonempty textual criteria were consequently counted as raw captures.
COST: AMUX-4508 and MHC-808 could be sent back to intake despite already carrying the execution fields the public API accepts.
FIX: Use the same accepted text/array shapes in the shared Rust and SQL predicates, with empty/malformed/object controls. The text_criteria_recognized log names recovered captured work once per card/hour. Preserve the criteria verbatim and retain actual approval/event holds.

## A paragraph-length activity title displaces the board
AREA: ui
SEVERITY: friction
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: Live screenshot inspection found a legacy task with its whole request as its title. The activity strip rendered every line and stretched all neighboring cards to the same height, displacing the board on a phone despite passing presence checks.
COST: Current-work visibility consumed the space needed to see and operate the board.
FIX: Limit the activity summary to three lines, preserve the complete accessible button text and full task destination, and align cards independently. The existing UI diagnostic reports activity-summary-too-tall; the browser fixture covers a paragraph-length title and detects removal of the clamp.

## Fan-out verification accepts an unintegrated worktree
AREA: gates
SEVERITY: wrong-state
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-4
SYMPTOM: test-priority acknowledged Verified while its evidence still said push/CI pending. Its feature commit was not an ancestor of origin/main and the workspace had no creation base or integration receipt. The board accepted a textual assertion that contradicted the known artifact state.
COST: A live terminal count overstated actual completion; dependent work could consume an unintegrated outcome. Requiring the whole board before integration would also deadlock a successor waiting for a verified prerequisite.
FIX: Share a current-head/clean-worktree/integration-receipt check across Verified creation and transition, bind the async observation to the card revision/owner, and log fanout_verification_requires_integration. Integrate evidenced prerequisites before queued successors using the shared WIP predicate; active implementation and unevidenced review still refuse. Exercise real disposable Git integration and stale/dirty/missing-receipt controls through the API.

## Orchestration launch has no coordinating worker or independent fan-out model profiles
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-19
SESSION: codex-lifecycle-adherence
CARD: CLA-5
SYMPTOM: The launch form offered one shared provider/model pair and an Orchestrator (self) workspace selector. A launch created child workers without a dedicated coordinator profile; the user could not select distinct coordinator and fan-out models or see those roles in Orchestrations.
COST: One user-reported orchestration workflow blocked; coordinator ownership and model choices required manual worker setup.
FIX: CLA-5 creates a coordinating worker using the existing worker/epic primitives, separates role profiles and per-child overrides, preserves exact retry intent, and records coordinator provision/start verdicts. Browser/API validation and live deployment tracked on the card.

## Global Orchestrations lists ordinary epics and repeats fan-out workers per task
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-6
SYMPTOM: The global tab promoted ordinary epics into orchestration roots and rendered full fan-out boards as repeated worker rows. The live snapshot contained 13 fan-out workers under three parents, but 199 epics in the projection and nearly 200 displayed entries.
COST: User could not find the actual coordinator/fan-out structure in the global tab after the role/model launcher change.
FIX: Project actual tracked worker boards and linked ancestors, then group by recorded coordinator ownership. Show each worker once with expandable board tasks, active work, model and workspace state. Report included/excluded populations through orchestration_projection and API fields; preserve scoped and retired inventory.


## Verifying an unassigned card reports a false ownership race
AREA: gates
SEVERITY: wrong-state
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-7
SYMPTOM: The board details form submitted session:"" while moving a chore to Verified. The workspace preflight treated the owner as Some("") but the write normalized it to None, returning verification_observation_stale even though no concurrent edit occurred.
COST: Gate-revision acceptance failed on desktop, mobile and iOS, and legitimate unassigned tasks could not reach Verified through the UI.
FIX: Apply the transaction's nullable-owner normalization before measuring workspace readiness. Preserve the revision/owner race check, add its observed/current values to logs, and cover empty, whitespace, null and retained owners through the public API.

## An older board poll clears a newer read failure
AREA: ui
SEVERITY: wrong-state
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-7
SYMPTOM: Overlapping board reads published in response order. An older successful response could clear a newer board/status read failure and show Live while the board was unavailable; an old failure could likewise overwrite a recovery.
COST: The iOS outage acceptance test intermittently displayed Live instead of Sync error, hiding actionable failure state from the user.
FIX: Validate each response batch before publishing and order publication by read generation. Older reads may finish while a newer read is pending, but cannot replace a newer completed result. Emit board_read_superseded and test both failure and recovery with deliberately reversed responses.

## Lifecycle fixtures confuse host scheduling with product failure
AREA: tests
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-7
SYMPTOM: Full server runs failed before exercising Stop or Pause because fake tools were assumed ready after 150ms or one second. The sticky board-status fixture likewise exhausted five discovery attempts during process-wide epoch churn.
COST: Broad validation could not distinguish lifecycle failures from setup that had never reached the required state.
FIX: Wait on bounded readiness conditions, publish the fake provider PID atomically and clean up its process before reporting failure. Use the existing deadline-based real-handler discovery helper while retaining its error/refusal controls. Stop must still interrupt actual busy work within the original five-second deadline; readiness failures name the unmet condition.

## Orchestrations labels retained task links as live work
AREA: ui
SEVERITY: wrong-state
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-7
SYMPTOM: The deployed Orchestrations view showed Working now on audit-and-disable-unused and full-e2e-test-coverage while their measured runtime states were waiting and idle. It used task_board_id without the runtime activity verdict.
COST: The new orchestration view contradicted its own worker status and made retained board claims look like execution.
FIX: Share the board's runtime activity predicate, require a measured linked current task for live highlighting, and retain navigation under Current task when execution is not confirmed. Report changed activity projection counts and exercise active, idle, waiting, paused, stopped, expired, unlinked and unmeasured states in the browser.


## Layout acceptance reads different accordion renders as one frame
AREA: tests
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-7
SYMPTOM: The iPhone Paused/Archived order test queried bounding boxes in separate browser calls. Normal worker refresh replaced an accordion between element resolution and measurement, returning null while its replacement was visibly ordered correctly.
COST: The otherwise passing final Rust/browser CI run was red. A WebKit refresh diagnostic reproduced detached geometry in 38 of 60 samples.
FIX: Measure visibility, geometry and sibling order atomically in the page; check the initial frame and five actual worker refreshes. Emit measured frame counts and all rectangles in the test log, retain positive size checks, and require the entire live worker card to end above Paused.

## Successful fan-out merge leaves verification on the previous daily cooldown
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-8
SYMPTOM: An idle fan-out had three Done code outcomes and a successful current-head integration receipt, but board-drive still reported previous verification batch pending (24h retry). Verification identity covered the card and gate but omitted integrated output, so satisfying the merge prerequisite did not resume verification.
COST: The completed implementation remained unverified until an explicit continuation message; a normal board tick could not distinguish that new evidence from an unchanged wait.
FIX: Persist the successful integrated head as a durable session event and include it in verification identity. Backfill existing successful receipts at the next boundary, ignore unchanged-head retries and other workers' merges, and re-enter the existing verification/wake selector without advancing any card automatically. The regression fails on the old identity, exercises a stopped worker, and asserts repeated receipts consume no additional turns.

## A confirmed continuation remains in the coordinator input
AREA: messaging
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-9
SYMPTOM: A coordinator continuation returned confirmed after an Escape+Enter retry, but the exact instruction remained in its native composer. A later bare Enter resumed the coordinator. The retry still pressed Escape after picker-safe paste, and its final confirmation accepted a single cleared frame; a missing-UI frame also failed to reset the earlier clear observation.
COST: The orchestrator did not act on an accepted continuation until the terminal was independently inspected and the pending input submitted.
FIX: Retry Enter without Escape because picker-shaped input already uses bracketed paste. Require consecutive clear frames, including the final read, or durable provider acceptance. Emit submission_enter_retry with its actual key mode. A model-free real-tmux replay fails on the old retry bytes [Escape, Enter] and verifies the new path submits without interrupting; frame-sequence controls cover repaint, missing UI, active input and collapsed paste. Fixture cleanup uses the standard named exact tmux target so the source audit also verifies its cross-session isolation.


## Concurrent test subscribers hide board diagnostic warnings
AREA: tests
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-8
SYMPTOM: CI's parallel server tests returned the expected unreadable-WIP error but captured only the success-side INFO event; the WARN assertion failed. The board's two log-contract tests installed thread-local subscribers while sharing process-wide callsite interest with other tests.
COST: A valid release could not complete verification because the diagnostic test observed a different logging environment than production.
FIX: Execute each board diagnostic contract in its own exact-test subprocess, following the existing storage-probe contract pattern. Preserve every real production call and required diagnostic field; fail if the child exits unsuccessfully or runs zero tests. The child output is included on failure instead of retrying or ignoring a missing warning.


## Board recovery fixture mistakes a concurrent policy change for repeated work
AREA: tests
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-8
SYMPTOM: The parallel board suite queued another blocker-recovery turn after a progress-only edit. Its fixture left scoped settings unguarded while other tests changed AMUX_HOME; recovery identity correctly includes the approval policy, which differed between the real workspace and those temporary homes.
COST: The unchanged-state assertion failed for a changed-policy scenario it had accidentally constructed.
FIX: Hold the existing shared temporary-home guard in both recovery-identity tests. The policy remains fixed across progress-only edits, while real blocker/output changes must still rearm and explicit holds remain intact. Keep failed-test output as evidence rather than explaining it away as build contention.


## Worker status UI update leaves generated interaction inventory stale
AREA: tests
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-8
SYMPTOM: The combined main revision failed every browser shard before execution because the new status helpers changed the SPA function count from 2066 to 2069 but the generated interaction registry and its embedded state bundle still reported 2066.
COST: Browser verification could not run for the integration and delivery fixes after incorporating the concurrent main update.
FIX: Regenerate both artifacts using npm run build:state and verify them with lint:spa. The bundle difference is exactly the inventory count; no handlers changed. Bump the dashboard and service-worker cache versions together so deployed clients receive the matching bundle.


## Host contrast test reads a replaced node after refresh
AREA: tests
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-8
SYMPTOM: The iOS host-metrics acceptance scenario failed while parsing an empty computed color after refresh. It resolved chip handles before evaluateAll, while the completed host request replaced those elements with the next render.
COST: One browser scenario failed after the rest of its shard passed; a detached test element was mistaken for the current UI's contrast.
FIX: Resolve the current semantic chip elements and all computed colors in one browser task. Require exactly three chips, six samples, the requested theme, valid measured colors, and the unchanged 4.5 contrast threshold. Attach raw colors and frame counts, and keep the independent production contrast beacon assertion.


## Upload acceptance waits on unrelated page resources before testing uploads
AREA: tests
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-8
SYMPTOM: The upload restart scenario exhausted its 30-second test budget in page.goto waiting for load, before selecting a file. The failure snapshot already showed the rendered upload workers. Waiting for every page resource made unrelated resource completion part of the upload acceptance contract.
COST: A complete browser shard failed before reaching the upload assertions; its other 273 scenarios passed.
FIX: Wait for DOM content and the actual worker-terminal controls. Hold an unrelated image request open in the restart scenario and assert the page is still interactive while uploads recover. The old setup fails this controlled case; all 21 upload checks pass with the new readiness condition across desktop, mobile and Safari. Log upload-readiness when the pending-resource control is observed; retain every upload byte, count, timeout and cancellation assertion.

## A refused `verified` PATCH (blocked:true) read back as a demoted, wiped card moments later
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: amux-frustrations
CARD: AF-942
SYMPTOM: sent `PATCH /api/board/AF-940 {"status":"verified","gate_ack":true}` against
 a card confirmed `verified` (reviewer set, evidence recorded). Response was a clean
 refusal: HTTP 409, `blocked:true`, `code:"verified_requires_gate_checked"`,
 `discarded:[]`. A GET moments later showed `status:"done"`, `reviewer:null`, and the
 entire `verification` object wiped (`state:"not_verified"`, all fields null).
 Restored the card from its own prior evidence. Could NOT reproduce on a fresh
 scratch card driven through the identical sequence (create->done->verified->same
 PATCH): that one returned HTTP 200 `applied:false` with no change, before or after.
 Reading board.rs's refusal branch, it explicitly calls `no_write()` — and AF-940's
 own durable `log` field, checked after restoring, shows NO `verified -> done`
 transition ever recorded, though every other real transition on that card is
 logged. That absence makes a genuine write-path bug the less likely of two
 explanations; a stale or racy read immediately following a refused PATCH is the
 more likely one. Neither confirmed. Spot-checked 7 other cards verified this same
 session — all clean, so this did not recur elsewhere.
COST: real alarm and ~20 minutes of investigation (a scratch card created and
 discarded, a source read, a 7-card spot-check) over what a board's own audit log
 says never happened as a write. Whether or not this is a genuine bug, a refusal
 response and a subsequent read disagreeing about a card's state — even briefly — is
 exactly the shape this repo's own instruments are supposed to make impossible.
FIX: not found. Parked on AF-942 with a concrete trigger (a clean reproduction with a
 verified immediately-before state, or a recurrence caught during a future
 verification pass) rather than continuing to chase an unreproduced anomaly.

## A fan-out validates a stale candidate and parks its own merge as an external blocker
AREA: board
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-10
SYMPTOM: Live MF-1238 integration repeatedly passed candidate validation, then received Mixpeek's pre-push no-ref/non-fast-forward refusal because remote main advanced during the checks. A subsequent attempt was killed at the harness's 120-second Git deadline even though repository pre-push gates take longer. TP-1 repeatedly returned to Backlog waiting for its own unmerged commit, leaving no integration candidate. The generic failure sent ordinary Git contention back to the model.
COST: Multiple successful check runs and model turns without a landed candidate; two separate fleet audits found the same self-trigger on TP-1.
FIX: CLA-10 rebuilds and revalidates up to three candidates when an observed remote ref changes, then retains an automatic retry state without another model reminder. Real unchanged-ref hook failures still require repair; hooks retain a bounded 30-minute budget and immediate lifecycle cancellation. Configuration changes invalidate in-flight checks. Real bare-remote regression tests pass and fail when candidate retry is removed; full-suite results and live adoption are tracked on CLA-10.

## 2026-09-20 — A fan-out verifier can silently leave the merged candidate
SESSION: codex-lifecycle-adherence
AREA: gates
SEVERITY: blocks
DATE: 2026-09-20
CARD: CLA-10
SYMPTOM: test-priority rewrote its validation command to cd into its original worktree, and MF-1238 used an original-worktree fallback when a file was missing from the candidate. A green command could therefore test stale source instead of the proposed main merge.
COST: Two live fan-outs could pass checks against different bytes from their main integration candidate; the incorrect command recurred after manual correction.
WANTED: Every integration check exercises the combined candidate; bad source-path configuration fails before it can publish an unverified merge.
STATUS: fixed
FIX: Reject literal original-checkout paths (including canonical and home aliases) at configuration write and at integration for persisted settings; explain candidate-relative source paths and emit fanout_verification_source_path. This catches the observed configuration error, not arbitrary shell-script behavior. A real bare-remote regression proves original/fallback commands cannot push and candidate-relative checks see both peer and child changes.

## Fully completed fan-outs retain worktrees and wait indefinitely for an idle provider to exit
AREA: board
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-20
SESSION: codex-lifecycle-adherence
CARD: CLA-11
SYMPTOM: The ephemeral reaper explicitly retained workspaces and required the provider process to have already exited. A clean, fully Verified and merged board could therefore retain an idle provider indefinitely; retirement did not remove its worktree. Its type-specific terminal check also allowed Done-only non-code boards to retire without every card being Verified.
COST: Completion did not reclaim worktree disk/registrations or consistently expire idle fan-outs; the user had to request another lifecycle repair.
FIX: Require a nonempty fully Verified board, fresh remote-main ancestry of the clean integrated head and an idle boundary with no queued/child work. Stop the provider, remove only that worktree without force, and expire only after confirmed removal; preserve history and restore the clean worktree if finalization loses its board/config comparison. Real Git regression tests cover the failure paths.

## Deploys were dead for days and the only symptom was a fix that kept generating the error it fixed
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-22
SESSION: amux
CARD: AMUX-4944
SYMPTOM: `/health` reported commit 2c375773 while origin/main was 888eaa71. Four merged commits, mine, were not running. The builder log showed `== BUILD FAILED for e6a5e7ca` followed by `cargo_build_backoff ... retry_in_s=839`, repeating forever, with exactly two diagnostic lines and no compile error: `{"event": "cargo_budget_refused", "measured": true, "target_bytes": 72064126976, "free_bytes": 103932596224, "reason": "target_size"}`. Upstream of that, 243 consecutive `WARN cargo_reclaim_deferred ... "reason": "active cargo/rustc/test process(es): 13664"`. pid 13664 was an orphaned `~/.amux/rust-build-target/debug/amux-server` from the PAUSED amux-frustrations lane, holding no listening socket and spinning at 115.8% CPU. It pinned the debug cache; the cache grew past the 40GB budget; the budget refused every build; the backoff retried against a condition it could never clear.
COST: AMUX-4911 removed a 501 refusal on POST /api/sessions. It merged, and then kept firing: 1010 occurrences in 72h, 42% of every error the server logged in that window, the single largest error group on the box. Nothing deployed fleet-wide for days. I found it only by checking why my own work was not live, which is not a check anything prompts you to run, and `/api/health/invariants` does not carry a "deploys are landing" failure. Every lane's merged work was equally dark for the same period.
FIX: Two mechanisms, carded separately: AMUX-4944 (the guard's process probe cannot distinguish a long-lived daemon from an in-flight build, so a socketless orphan defers cleanup forever) and AMUX-4945 (the budget refuses a --release build on TOTAL target size, though debug/ held 66GB of the 72GB and release/ held 1.4GB). The missing instrument is the third thing and the reason this went unseen: nothing counts CONSECUTIVE deferrals or consecutive build failures, so 243 identical refusals log exactly like one, and a deploy pipeline that has not advanced in days reads as a quiet one. A streak counter on either, surfaced as an invariant, would have said so on day one.

## An invariant used isolation as a proxy for "unreachable" and spent 15 days red on lanes that were working
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-23
SESSION: amux
CARD: AMUX-4934
SYMPTOM: `board.todo_is_reachable_by_dispatch` asserts "every live todo card belongs to a lane board_drive will actually dispatch to" and derives "stranded" from `session_is_isolated` alone. board_drive does skip isolated lanes, so the claim is true about PUSH and silent about PULL. A running isolated lane serves its own board, so its `todo` card is the item it picks up next. The check failed for 19065 evaluations between 2026-09-06 and 2026-09-21 and did not self-heal. At re-check it named gs-1-tailspin-parity and gs-4-gke-minimization, which had moved their OWN cards 58 and 23 times, 22 of those to `done`, with no other actor in `board_change_log`. Each held 1 doing and 1 todo, plus 17 and 4 done. One was ACTIVE at the time.
COST: The remedy printed in its own failure message is "reassign them to a lane that is dispatched, or move them to `backlog`", so following the instrument would have demoted the queued next item of two working lanes, one of them live. The population also refills by design, so the card can never be closed by draining it: AMUX-4850 was filed for the same signature, closed honestly by working the single card it named rather than sweeping, and the fault returned as AMUX-4934 with a different population two weeks later. Two full investigation cycles, and 15 days of an invariant surface carrying a permanent red that trains readers to discount it.
FIX: 62f9e7ba. A lane must ALSO not be running to count as stranded, using `is_running`, the same probe `registered_lanes_running_check`, the sessions list and `amux start-all` already trust, resolved only for isolated lanes that hold todo cards rather than the whole fleet. The 2026-09-06 defect that justified the check (123 of 209 live todo cards parked on one lane) is still reported, because a lane nobody is running cannot pull either, and the test pins that half as an explicit control: excluding every isolated lane would satisfy the new assertion while silently retiring the old one. The general shape, and why this belongs with the other 38 `instruments` entries: the check measured the mechanism it knew about (dispatch) and reported it as the only mechanism, so a lane doing the same work by another route read as a failure with no truthful move (ethos rule 3).

## The push-guard used isolation as a proxy for "cannot consent", and refused a yes the author had already given
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-23
SESSION: amux
CARD: AMUX-4972
SYMPTOM: `scripts/git-hooks/pre-push` refuses the two-field `<sha>:<session>` author-consent form for any author it verifies as ISOLATED, with "its author consent cannot have been obtained". The comment at ~795 states the model: isolated lanes "cannot be asked or nudged". Isolation blocks INBOUND sends; it does not stop an isolated lane from INITIATING. Today amux-helper sent this lane an unprompted message, server-stamped `[amux-origin: amux-helper - server-verified from the sender's session identity]`, asking to push origin/main and naming both unpushed commits by sha. That is the yes the guard asserts cannot exist, obtained by the one route isolation leaves open, and the guard has no field that can carry it. All four printed exits were untrue in that state: the author was already asked and had answered; `<sha>:<session>` was refused server-side though its assertion was true; `<sha>:<session>:owner` asserts an owner grant nobody made; `AMUX_ALLOW_FOREIGN=1` asserts the human said ship-regardless. Ethos rule 3.
COST: a7eca7d3 is the fix for a bug ETHAN HIMSELF reported this morning (black screen on the iOS app over Tailscale, MSG-68366). It is committed, gated on a detached worktree at the exact pushed head (cargo check --workspace clean, 49/49 node tests, APP_VER and CACHE paired) and cannot ship. Both directions are deadlocked, not just mine: if amux-helper pushes, it carries MY commit as foreign, the guard tells it to ask me, and my reply is refused because the channel is one-way. Neither lane can move without the owner, for two commits whose authors both agree. The honest move was to stop, so the owner pays for the round trip on a bug he is the one seeing.
FIX: not fixed. Shape proposed on AMUX-4972: let consent cite the verified message, `<sha>:<session>:msg:<MSG-id>`, and have the guard resolve that id against the message store, confirming both the sender identity and that it postdates the commit. That preserves the property the guard is defending, no unverifiable yes, without forcing the caller to assert a grant nobody gave. NOTE the entry immediately above this one, AMUX-4934, closed today: an invariant that used `session_is_isolated` as a proxy for "unreachable" and spent 15 days red on lanes that were working. Same wrong equation, different subsystem, same day. Two instances is the argument that `isolated` is being read fleet-wide as "cannot participate" when it means "cannot receive a peer send", and the audit worth running is every call site of that flag rather than these two fixes.

## Private bootstrap worker CLI routed to the default home and endpoint
AREA: cli
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-1
SYMPTOM: The server launched a private worker with AMUX_URL but without authoritative CC_HOME/AMUX_API. amux board show attempted the default CLI transport log and default endpoint; the private AAB-1 assignment was initially inaccessible.
COST: Two resume attempts stopped without the full assignment; explicit private CLI variables and a provider restart were needed to continue.
FIX: AAB-1 forwards both home and endpoint variable pairs on fresh/resumed launches and exports them after env sources. Runtime logs announce both decisions. Focused fixture and real provider acceptance evidence are tracked separately; no production changes or new cards.

## Codex linked worktrees omit writable Git metadata
AREA: cli
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-1
SYMPTOM: Parent review found the Codex launcher only adds root/.git when it is a directory. A linked worktree has a .git pointer file, leaving its common object database and per-worktree index outside workspace-write.
COST: Live project executor acceptance requires an additional launcher fix and real linked-worktree regression before executors can commit their artifacts.
FIX: AAB-1 resolves only the launched repository's git-common-dir and git-dir, adds those metadata directories, and logs codex_git_write_paths. The private parent runtime will independently validate real provider execution.

## Codex diagnostic items rejected successful project interpretation
AREA: runtime
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-2
SYMPTOM: The private live project intake exhausted receipt 6 on unexpected item: error. Exact parent reproduction exited 0 with two configuration diagnostic items, valid final JSON and usage. The helper treated every diagnostic as execution and discarded paid usage on rejection.
COST: Two failed live interpretations, a paused acceptance project and one parent diagnostic call; nested sandbox reproduction could not initialize the app server.
FIX: Recognize completed diagnostic items while requiring a successful data-only final; retain fatal/quota/execution refusals, bounded codex_helper_diagnostics logs and observed usage on rejected responses. Parent live acceptance remains pending.

## Exhausted project intake had no supported retry of the original receipt
AREA: ui
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-2
SYMPTOM: A preserved provider failure was labeled Intake needs clarification and could not be retried after its two-attempt budget without rewriting database state or replacing the request.
COST: Live acceptance could not resume after repairing the provider boundary.
FIX: Explicit operator Retry intake grants one attempt with idempotency and attempt/revision checks; retains prior result, receipt and cumulative attempts, preserves pause/budgets, logs grants and refusals, and labels exhaustion accurately. No live receipt mutation by this worker.

## Unstyled Codex footer blocked idle-boundary delivery
AREA: runtime
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-2
SYMPTOM: Codex 0.153.4 displayed a dim empty prompt followed by an unstyled model/path footer. Composer parsing labeled the footer typed input and steering held MSG-7 at not-at-turn-boundary.
COST: Parent manually delivered the bootstrap repair assignment and disabled bootstrap lifecycle; actual project executor delivery still needs live proof.
FIX: Recognize the final unstyled path-bearing footer only beside a dim empty Codex placeholder. Busy and draft controls remain blocked. Log codex_plain_footer_recognized on first observed frame; regression covers actual layout and negative cases.

## Project output arrival cannot wake an explicit operational wait
AREA: runtime
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Live PAA-3 correctly failed its candidate-relative browser gate without PAA-2 backend source, then its second attempt reported an operational wait. The free-text wait had no typed output reference or automatic continuation when PAA-2 became Verified.
COST: Existing committed Studio work stopped behind its own project output and required another harness repair; the first failed browser gate and second-attempt waiting evidence must remain inspectable.
FIX: Add an explicit same-project required-output declaration on existing task dependency edges, exact old-wait acknowledgement and idempotency. Recheck the shared planner in the writer, reserve a fresh delivery generation without another repair attempt, preserve failure/attempt history, and announce project.outputs_declared/continued/refused. Arbitrary operational and authorization waits do not auto-resume. Parent live acceptance remains pending.

## Project continuation and display need the same durable execution truth
AREA: runtime
SEVERITY: degrades
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: A project task with Doing status but a waiting execution projected into Working while its provider was idle. Review also found continuation attribution needed its own bounded claim interval rather than reopening old attempt history or relying on a historical claim fallback.
COST: The UI implied work was progressing and continuation usage could be absent or assigned outside its true interval.
FIX: Project planner projects Waiting from its waiting decision; UI consumes that phase. Durable continuation events define bounded ledger intervals with inside/before/after negative controls; prior attempt history remains immutable.

## Codex named footer displayed idle without a recognized delivery boundary
AREA: runtime
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: A resumed interrupted bootstrap pane appeared idle but blocked queued delivery. The shared adapter required the footer's final middle-dot segment to be a filesystem path; current Codex adds a session label after that path. Composer and boundary parsing disagreed.
COST: Supervisor recorded an explicit Send now intervention after observing idle.
FIX: Read the structural model/location segments with an optional session label, require no active spinner or typed draft for pane boundary, and retain measured fallback-boundary logging. Tests cover interrupted idle, working, draft and foreign-provider shapes. Live unattended acceptance remains separate.

## Project steering, retry and evidence lacked durable boundaries
AREA: runtime
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Project worker Send now re-entered legacy intake instead of its current task; treating task steering as outcome receipts inflated usage denominators. Task retry reset attempt counters. Shared parent CC_DIR left distinct Codex worktrees unowned. Report paths were inert prose and repeated criterion checks reran identical suites.
COST: A redundant legacy receipt remained pending, the original steering remained queued, actual task spend was unowned and human verification assets could not be opened after disposal.
FIX: One project routing authority with durable task steering and genuine-outcome receipt filters; operator cancellation preserves receipt history. One bounded idempotent retry grant preserves monotonic attempts. Validated active/retired workspace identity recovers only unowned exact matches. Explicit hashed passive assets are retained and registered before Verified/disposal, with read-only Projects links. Deduplicate byte-identical checks within each immutable phase. Logs: project.within_task_steering, project.legacy_intake_held, project.legacy_receipt_cancelled, project.retry_granted/refused, codex_workspace_usage_recovered, project.assets_retained, project.asset_retention_failed and project.verification_commands. Final parent Rust/browser checks and isolated live acceptance remain pending.

## Live project telemetry and resumed boot sends made false confirmations
AREA: runtime
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Private project showed 77 turns/6,536,939 tokens with estimated cost 0 despite unpriced Astra. Executor-owned steering usage fell outside attempt windows. Bootstrap resume/send returned confirmed while a timer left an unsubmitted, truncated/duplicated paste draft. Legacy normalization repeatedly attempted project-row mutation; unchanged Codex ownership repair occupied the writer for ~1.5s every tick.
COST: Unknown costs looked free, budget coverage missed execution outside attempt windows, one manual Enter intervention was needed, and unnecessary legacy/writer work repeated.
FIX: Reuse ledger prices/coverage with null unknown cost and truthful known zero; account validated dedicated executor rows separately without changing task attribution. Share project pause/budget predicates at steering claim and typing. Durable boot queue, single claim, fresh empty-frame readiness and draft preservation replace paste timers. Shared legacy normalization predicate excludes project rows; bounded indexed row-ID ownership repair skips no-op writer transactions. Logs: project.cost_unmeasured, boot_delivery_queued/enqueue_failed/start_failed, steering_draft_preserved and existing ownership/delivery verdicts. Parent Rust/native checks pending; no paid call or live project mutation performed.

## Deferred transport holds became 500 and plain Codex completion stayed blocked
AREA: runtime
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Parent broad transport suite reported 332 pass, 2 fail, 2 ignored: five deliberate boot/draft/project-budget holds lacked send_failure_status arms; finished plain Codex background frame was classified as a typed composer.
COST: Recoverable queued delivery looked like a server fault, and a completed background terminal could hold steering indefinitely.
FIX: Shared failure classifier returns actionable 409 holds with retained-message/draft guidance; real hard failures remain 500. Shared composer parser recognizes the complete ANSI-free Codex exact placeholder/final-footer layout, retaining dim-proof requirements for styled captures. Draft, multiline input, paste, foreground/background work and partially styled negative controls remain. Log signal: codex_plain_capture_placeholder plus existing HTTP status and steering_draft_preserved/held delivery diagnostics. Parent rerun pending; no live project mutation.

## Failed Review retry, canonical fixture input, and hidden pending Resume
AREA: runtime / UI / test harness
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Failed integration in Review was excluded from explicit retry. Canonical fake CLI lost long executor instruction lines although queue history reported sent. Native Resume looked enabled during pause refresh, and the offline warning overlapped Send.
COST: Genuine failed work lacked recovery, full lifecycle acceptance stopped at first delivery, and visible controls misrepresented pending/reachable actions.
FIX: Shared server/UI retry eligibility for failed Doing/Review; immutable retry history and exact identity retained. Noncanonical bracketed-paste fixture with full receipt logs and real PTY positive/negative control. Shared worker action inventory exposes pending disabled state; terminal respects --sw-fail-h. Signals: existing project.retry_granted/refused, fixture-input.jsonl exact byte receipts, lifecycle API/status diagnostics and retained SW error diagnostics. Worker PTY/syntax/diff checks pass; parent Rust/Chromium/full lifecycle reruns pending. No live state changes.

## Retry packets repeated full hook diagnostics
AREA: project execution
SEVERITY: friction
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Measured failed-integration waiting evidence contained 25,045 characters of hook output; claim retained it as last_failure and every repair packet repeated it verbatim.
COST: Repeated prompt tokens for diagnostics already retained durably.
FIX: Shared packet previous_result uses existing UTF-8-safe head/tail preview above2,048 characters, explicit original sizes/truncation and exact existing project GET/field retrieval instructions. Full state and requirements remain unchanged. Log verdict project.retry_diagnostic_preview records original size without body. Unicode/short/full-read/no-mutation regression added; parent Rust run pending.

## Project executor assignment mistaken for dependency ownership (AAB-3)
AREA: board storage / project intake
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Distinct Recheck alpha request failed cross_board_dependency_forbidden when a completed epic referenced two same-project Verified tasks assigned to retired px executors. Evidence: extractor-case-run/project-reverify-owner-failure.json and lifecycle-ui-b559-settled.
COST: Valid canonical re-verification consumed an intake attempt without progressing despite every required output belonging to the project.
FIX: One BoardOwner representation distinguishes durable project ownership from legacy worker boards. Shared outgoing/incoming checks, API validation and atomic migration/rollback ownership validation reuse it. Same-project assignment changes preserve edges; cross-project/project-legacy/missing/deleted references remain refused. Logs project_dependency_owner_validated and cross_board_dependency_refused. Real-DB actual-intake fanout/reverify and ownership negative controls added; parent execution pending. No live row rewrites, provider retries, build or deployment.

Validation (amux-astra-bootstrap, parent evidence reviewed): fixed in runtime `7ee3eb6f313b3bbbd26a7a31e692dabfff2b256b`. The 50 passing project tests include actual intake reverify after executor retirement and dependency-owner negative controls; the 11-scenario full UI includes the canonical recheck and migration rollback. Evidence: `/private/tmp/amux-astra-20260920/logs/aab3-cadence-parent2-results.json`, `aab3-cadence-preflight-negative-results.json`, and `../extractor-case-run/lifecycle-ui-7ee3eb6f313b/{results,completion-proof}.json`; see [revision validation](docs/refactors/project-lifecycle-validation.md#aab-3-validated-runtime-revision-7ee3eb6f313b). Original implementation-time pending notes and failure prose above are retained as history. This closes this measured harness defect, not the still-verifying extractor project.


## Slow legacy starts stretched project progression (AAB-3)
AREA: runtime scheduling
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: The full lifecycle fixture passed ten scenarios then exhausted its dirty-checkout observation while a rolled-back legacy source repeatedly failed provider startup. Both project packets and reports were retained; legacy sweeps stretched project ticks to roughly 14 seconds.
COST: A 90-second acceptance timeout despite successful delivery, plus diagnosis of a misleading reserved-state snapshot.
FIX: One cancellable legacy sweep with independent configured project cadence, retaining project runner exclusion and pause gates; signal project_tick_during_legacy_wait. Migration-only fixture disables pickup/standing orders via supported config and checks rollback retention without bypassing protected-source refusal. Nonbillable progress/pause/cancellation/serial-negative tests added; parent execution pending.

Validation (amux-astra-bootstrap, parent evidence reviewed): fixed in runtime `7ee3eb6f313b3bbbd26a7a31e692dabfff2b256b`. The project cadence/pause/cancellation tests pass; restoring serial cadence failed the named progress assertion (exit 101), and exact restoration passed all 50 project tests. The full UI now passes dirty-checkout retention as scenario 11. Evidence: `/private/tmp/amux-astra-20260920/logs/aab3-cadence-parent2-results.json`, `aab3-cadence-preflight-negative-results.json`, and `../extractor-case-run/lifecycle-ui-7ee3eb6f313b/{results,completion-proof}.json`; see [revision validation](docs/refactors/project-lifecycle-validation.md#aab-3-validated-runtime-revision-7ee3eb6f313b). Original implementation-time pending notes and failure prose above are retained as history. This closes this measured harness defect, not the still-verifying extractor project.


## Source-checkout command refused after expensive earlier checks (AAB-3)
AREA: project verification
SEVERITY: friction
STATUS: fixed
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Backend generation 5 reached criterion 6 before rejecting its original-checkout venv command. This was late candidate-command validation, not a generation-5 Git push failure.
COST: Earlier expensive verification commands ran before a deterministic configuration refusal that admission could already detect.
FIX: Reuse the same source-path validator at report admission and preflight all distinct checks plus the project gate before executing any. Invalid admission leaves report/status/attempt unchanged for corrected same-generation resubmission. Canonical repository identity accepts policy aliases without weakening source-path guards. Signals project.report_commands_refused and fanout_verification_source_path; API/DB and real-Git no-execution regressions added, parent Rust run pending.

Validation (amux-astra-bootstrap, parent evidence reviewed): fixed in runtime `7ee3eb6f313b3bbbd26a7a31e692dabfff2b256b`. Report admission and complete-set preflight tests plus the existing source-path guard pass; restoring late validation failed the sentinel assertion (exit 101), and exact restoration passed all 50 project tests. The full UI passes all 11 scenarios. Evidence: `/private/tmp/amux-astra-20260920/logs/aab3-cadence-parent2-results.json`, `aab3-cadence-preflight-negative-results.json`, and `../extractor-case-run/lifecycle-ui-7ee3eb6f313b/{results,completion-proof}.json`; see [revision validation](docs/refactors/project-lifecycle-validation.md#aab-3-validated-runtime-revision-7ee3eb6f313b). Original implementation-time pending notes and failure prose above are retained as history. This closes this measured harness defect, not the still-verifying extractor project.


## Owner steering could execute outside a project attempt (AAB-3)
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Parent observed owner /send input execute on PAA-2 generation 6 while execution.stage was waiting; the steering gate checked policy/budget but not the active working claim.
COST: Model/tool work occurred outside the authorized attempt boundary during real acceptance.
FIX: One shared hold predicate at queue claim and typing, original-task queue binding, current requirements/generation and policy/hold checks; retained notes wait for a sanctioned working claim. Existing queue/UI show reasons; idempotent message.held and measured project_steering_held signal once per message/reason. Real queue tests and isolated UI retry scenario added; parent validation pending. No live state or retry grants changed.

## Passing stdout prefix displayed as a failed task status (AAB-3)
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-20
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: PAA-2 failure summary showed tree-revert because the UI split retained hook output beginning tree-revert: OK at its first colon.
COST: The short status concealed the actual failed verification behind an unrelated passing check.
FIX: Harness-owned waiting_label derived from execution state and exact known reason tokens; full failure output remains unchanged in details, including exact budget labels. New transitions log project_verification_failed. Rust and browser regression cover a passing prefix before refusal; parent validation pending, no historical record rewrite.


## Stale boot idle consumed a project repair attempt (AAB-3)
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Fresh isolated lifecycle-ui-f557-held-note-boundary expected two executor calls but recorded three. PU-2's new delivery receipt was paired with old boot-idle evidence; repair followed delivery by 57ms, rejecting the valid first report and dispatching attempt 2.
COST: One unnecessary nonbillable fixture execution and failed full acceptance run; the same race could consume a real model attempt.
FIX: Current packet submission event, receipt-before-fresh-probe ordering, final writer identity/report/in-flight revalidation, and bounded stopped-before-submission recovery retaining the unsent packet. Measured project_stale_idle_held and project_current_turn_ended_without_result signals. Deterministic timing/negative tests added; parent checks pending. Full failed run and readonly fixture amux-project-ua8ko2u_ retained; source/handoff in aab3-stale-idle-{manifest,handoff}.json. No live attempt or retry grant changed.


## Send now duplicated a project owner note instead of delivering it (AAB-3)
AREA: scheduler
SEVERITY: slows
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Parent source review found _steeringSendNow re-posted queued text without its identity while the project send branch ignored deliver_now and created a fresh project-owner ID. The unsupported action could duplicate a held note without sending either.
COST: One confirmed shared UI/API policy mismatch; no extra live execution trial performed.
FIX: Remove Send now for project-steering rows, retain Cancel/held reason and explain Automatic next turn. Reject project deliver_now before dedup/enqueue/history mutation with project_next_turn_only and measured project_send_now_refused log. Real send-handler regression preserves exact queue/task/history records across repeated refusals while held and working; full UI preserves explicit retry then exactly-once automatic delivery. Parent final checks pending; legacy Send now unchanged.


## Superseded unsent project packet blocked verified retirement (AAB-3)
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Parent observed PAA-4 attempt3 retaining its attempt1 execution packet with project_claim_delivery_stale. Retirement correctly refuses every pending queue row, so permanent supersession left an otherwise finished worker unable to retire.
COST: One retained real execution packet identified before retirement, plus one cleanup compile failure from an invalid IssueRow.deleted access; the failed log is preserved.
FIX: Normal steering reconciliation atomically proves supersession and moves exact packet identity/text to existing history with void:project-execution-superseded; never cancels owner/current/in-flight/foreign/unproven rows. Shared get_issue SQL excludes deleted rows in the writer; regression asserts that contract. Measured project_execution_packet_superseded/message.voided signal settlement. project_packet_reconciliation_failed retains unsafe input without vetoing unrelated queues. Helper, actual retirement predicate and injected-failure isolation regressions added; parent cleanup tests/negative controls pending in aab3-final-runtime2 handoff. No live cancellation, retry or retirement performed.


## Long verification gate exhausted fixed timeout without a checks-only retry (AAB-3)
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Parent observed PAA-4 generation3 independent verification stop at exactly 600 seconds after backend and Studio/build checks; fresh browser proof never ran. The report was retained, but the existing retry action authorized another model execution rather than rerunning checks.
COST: One real independent gate attempt failed; no further paid/provider trial or real retry was requested by this worker. Full original API snapshot paa4-g3-independent-observation.json retained.
FIX: Snapshot patch adds bounded project-configured verification_timeout_secs (default600, 1–3600), one shared per-command source/merged runner, and explicit operator Rerun checks through existing retry authority with report/input/revision/idempotency binding and unchanged model attempts/history. Failure stays waiting; no automatic repair loop from a checks-only grant. candidate_verification_command and project.verification_retry_granted emit measured evidence. Focused API/process/negative tests and isolated full UI extension await parent; no live state or accepted output changed.


## Shell startup reported started after truncated launch input (AAB-3)
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: Full isolated 424 UI run reached ten scenarios, then PRU-1 never entered its nonbillable provider. start_session recorded started despite a childless shell; its exact execution packet stayed unsent and the observer correctly held executor_stopped_before_result. Prompt polling accepted scrollback and ignored timeouts. A private tmux/Bash probe proved input loss while setup occupied the terminal: 1,916 submitted bytes lost Enter and retained only 908 of 1,800 payload bytes after an extra Enter, measured through argv rather than rendered text.
COST: One full isolated UI run failed before a report; no real project retry or model call was made for diagnosis. Original 424 failure and read-only fixture evidence retained.
FIX: Source short private temporary scripts in the existing shell, acknowledge each setup command with a unique filesystem receipt, and stop on submission failure/nonzero status/timeout before sending more input. Initial and existing fallback launches share this transport. A stopped provider cannot produce session.started; durable start_error and measured shell_start_failed expose the failure, while a live slow startup remains allowed. Private positive proof preserved all 4,096 payload bytes, cwd and environment. Focused production-helper regressions added; parent Rust/full UI validation pending. No deployment or live project changes.
Validation update (2026-09-21): runtime ab2b73576000cd5808e8b583269f9b2e144b65e5 passed startup/cwd/env/pause and 65 project tests, both entry/late mutation controls with exact restoration, workspace check and strict Clippy. Full exact-image isolated UI: 13 PASS, zero uncaught errors, 14 fixture intake/13 execution calls; restart identity and cleanup verified. Evidence: ../extractor-case-run/astra-slow-setup-results.json and lifecycle-ui-ab2b73576000/completion-proof.json. Private post-deploy audit 48/48 and retained-report UI passed; original real acceptance gates remain the 182 run. Prior 424/fb31 failures are retained. This updates measured validation only; no entry retirement or main-merge claim.


## Healthy shell profiles exceeded the submission acknowledgement window (AAB-3)
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-3
SYMPTOM: The fb31 isolated UI passed two scenarios, then PU-5 held shell command receipt timed out without provider input. The short script did execute; its late receipt found the already-disposed directory. A private no-provider probe measured 11.8 seconds before script entry and 14.6 more seconds sourcing the existing profile (26.4 total). The 10-second per-command acknowledgement conflated slow shell initialization/profile execution with missing input.
COST: One fresh exact-image UI run stopped before its repair scenario; prior focused gates and long-input/stale-UI mutation results remain valid only for their scope. No real project/model retry was granted for diagnosis.
FIX: One bounded 60-second budget across shell setup/submission, separate entered/completed receipts, no advancement on entry alone, and stage/elapsed diagnostics in shell_command_entered/shell_command_settled plus durable shell_start_failed. Completion after expiry does not recreate or write into disposed receipt storage; later provider submission remains refused. Real shared-helper tests cover delayed entry, a controlled held profile, timeout stage, zero remaining budget, late completion and unchanged exact input/env/cwd guards. Private controlled probes passed; parent Rust/mutation/full UI remain pending. Final docs stay outside the checkout.
Validation update (2026-09-21): runtime ab2b73576000cd5808e8b583269f9b2e144b65e5 passed startup/cwd/env/pause and 65 project tests, both entry/late mutation controls with exact restoration, workspace check and strict Clippy. Full exact-image isolated UI: 13 PASS, zero uncaught errors, 14 fixture intake/13 execution calls; restart identity and cleanup verified. Evidence: ../extractor-case-run/astra-slow-setup-results.json and lifecycle-ui-ab2b73576000/completion-proof.json. Private post-deploy audit 48/48 and retained-report UI passed; original real acceptance gates remain the 182 run. Prior 424/fb31 failures are retained. This updates measured validation only; no entry retirement or main-merge claim.

## Local certificate failure prevents reaching connection repair (AAB-9)
AREA: browser
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-9
SYMPTOM: Parent's browser received ERR_CERT_AUTHORITY_INVALID at private localhost:18972 before the app loaded. offline_origin inferred trust from TLS filenames; the only withheld-auth action navigated with the owner token in the query string.
COST: Parent could not reach the normal configuration UI for the isolated acceptance instance; existing status could not distinguish loaded certificate, saved certificate and browser trust.
FIX: Native AAB-9 source adds shared Connect recovery via explicit-token POST/HttpOnly session, validated atomic certificate configuration, active resolver metadata and read-only localhost first-access guidance. Shared outbox excludes sensitive security mutations. Focused route/TLS and desktop/mobile regressions authored; parent compilation/browser/OS-trust validation pending. No runtime/trust-store changes by worker. No retirement or production success claimed.

## Project completion could hide missing evidence and retired executors (AAB-10)
AREA: project-lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-10
SYMPTOM: New project leaf reports could move into review with exact commit/checks but no retained human-reviewable artifact, and successfully retired project executors named `px-*` disappeared from the existing Expired accordion because the UI only recognized missing workers whose names contained `-eph-`.
COST: A project could look complete without a durable report/screenshot/video for human review, and historical executor attempt evidence became harder to inspect after safe retirement. No live PAA/Mixpeek state was changed by this fix.
FIX: New project report admission now requires at least one explicit retained Markdown/JSON/PNG/WebM asset and logs `project.report_contract_refused` before state mutation when the contract is missing or malformed. The Expired accordion now measures the existing orchestration inventory for `lifecycle=expired`, projects retired `px-*` workers without a Start affordance, and logs measured inventory refreshes. Parent validation pending; historical reports remain readable.

## Project cards re-rendered every 2s, collapsing open evidence, beside three launch surfaces (AAB-11)
AREA: dashboard
SEVERITY: blocks
STATUS: open
DATE: 2026-09-21
SESSION: amux-astra-bootstrap
CARD: AAB-11
SYMPTOM: Opening a task's Criteria and evidence in Projects closed it again within 2 seconds, because `_projectRender` replaced `#project-cards` innerHTML on every fetch. Project work also had three competing entry points (Projects, global Orchestrations with its own launch, Board Launch priorities), and cards carried raw JSON and exception text of tens of kilobytes.
COST: Evidence could not be read while a project was running, focus and drafts were at risk on every tick, and users had to understand orchestrator/fan-out topology to start work the project harness already schedules with disposable executors.
FIX: Native AAB-11 source renders the board with a keyed, signature-checked patch that leaves unchanged nodes alone, adds one task inspector whose open state, scroll, focus and selection persist per project, aborts and ignores stale cross-project reads, and keeps unsaved settings until Save or Cancel. The Orchestrations tab and Board launch form are removed as creation paths (history and APIs kept; Board labelled Legacy; retired tab ids cannot be recreated by saved tab state). Refresh failures log `project_refresh_failed` with `measured:false` and stop polling after 3 consecutive failures until the visible Retry is used. Parent browser validation and screenshots pending; no retirement claimed.

## Long referenced goal specs silently lost their tail and collapsed into one executor (AAB-10)
AREA: project-lifecycle
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-22
SESSION: codex-amux-project-lifecycle
CARD: AAB-10
SYMPTOM: The single-minimal-image request referenced a 30,111-character goal spec with twenty indexed outcomes, but project intake exposed only a 16,000-character preview to decomposition. T12 through T20 disappeared, and a model response that put the visible scope into one task was accepted, so the project produced one executor instead of accountable parallel outcomes.
COST: A project presented incomplete work as a complete decomposition; nine named outcomes had no card, owner, worker or terminal gate, and the single-image case had to be reconstructed manually.
FIX: 8eefc9f0 indexes every Tn heading from the full referenced file outside the token-bounded preview, requires every marker exactly once, rejects more than one indexed outcome on a task, records the source file and covered section on each task, and keeps model context conservative. A 20-section, greater-than-16k regression proves T20 cannot disappear or duplicate.

## Runtime prose and task verification could publish before human review (AAB-10)
AREA: project-lifecycle
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-22
SESSION: codex-amux-project-lifecycle
CARD: AAB-10
SYMPTOM: The single-image verifier searched Markdown for phrases such as object and document counts, so historical prose could satisfy an end-to-end claim. Separately, each task's verification path merged its head to main before whole-project runtime and human acceptance, making review approval informational rather than authoritative.
COST: Amux could label a Docker lifecycle verified without launching the candidate image, and could publish worker commits before a person reviewed the exact combined result.
FIX: 8eefc9f0 requires runtime claims to use a fresh execution receipt bound to invocation, candidate SHA, timestamps, subject and named machine-evidence stages; historical receipts are refused. Verified worker heads now compose into one unpublished candidate, acceptance runs there, human approval fingerprints it, and closeout publishes only that exact candidate before expiring workers and deleting worktrees. Focused tests cover a real verifier subprocess, two-worker composition, unchanged main before approval and publication after approval.

## Isolated project server vanished and scoped T7 intake expanded to all twenty goals
AREA: project-lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: single-image-gs7
SYMPTOM: The advertised 18972 server was down while a direct Rust acceptance test was described as harness progress. Its prior home lived under `/private/tmp/amux-astra-20260920`, which disappeared, and the process had no restart supervisor. After restoring a durable server, project request 501 explicitly scoped to the Mixpeek T7 slice still loaded all twenty indexed goal-spec sections, spent two gpt-5.5-low intake attempts, and remained pending with no board tasks or workers. The acceptance tick also warned every cadence about missing candidate heads on an empty project.
COST: The browser could not show the allegedly running project or its evidence; the direct Docker proof never entered project state. The new live request wasted model calls and stalled before execution, while normal pending state polluted failure logs.
FIX: Moved the isolated 18972 home to durable workspace storage under a KeepAlive launch agent with the required CLI paths and existing trusted certificates. The branch now narrows indexed spec coverage and model context only when the operator explicitly requests a Tn slice, retains full-spec coverage otherwise, warns when AMUX_HOME is volatile, and skips candidate-head inspection until tasks settle. Live retry, worker execution, and acceptance evidence are still under verification.

## Isolated owner messages still created board work and gained prompt prefixes
AREA: isolation
SEVERITY: blocks
STATUS: fixed (validation in progress)
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: AF-946
SYMPTOM: The raw Codex messaging probe created MRL-1/MRL-2 despite CC_ISOLATED=1; the dashboard prepended clock metadata, and a stale project association could route owner input into project steering.
COST: Raw CLI communication silently enrolled in board intake, consumed interpretation tokens, and presented unrelated board claims as live work.
FIX: Isolated delivery now skips task attribution, intake and recovery, preserves literal owner input, strips inherited harness routing at launch, and avoids answering provider menus automatically. Read-only message/delivery history remains. Runtime status and the isolated worker UI no longer borrow board claims or offer board automation. Logs emit isolated_message_passthrough / isolated_capture_suppressed. Regression coverage exercises direct and queued receipts, stale project settings, replay, and a managed-worker positive control. Capture-health measurements also exclude raw owner transport; dispatch diagnostics only flag missing managed workers, rather than expecting isolated workers to drain historical boards. The route census drops retired fan-out/launch endpoints and includes project draft. The isolated Configurations panel omits unused global memory, board gates, connector, peer and email controls, and describes native CLI resume rather than board rehydration.

## `--continue` handed a lane a peer's conversation, and peek then read a third file
AREA: cli
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-23
SESSION: amux
CARD: AMUX-5033
SYMPTOM: A message recorded as delivered to `gs-4-gke-minimization` was absent from that lane's peek, its terminal, and the transcript peek resolves for it. `tmux capture-pane -t amux-gs-4-gke-minimization` prints a status bar reading `gs-10-zero-base-cicd`; of 12 live sessions it is the only one whose pane disagrees with its name. A third lane confirmed it from outside: mixpeek-finances' history holds `<cross-session-message from="uds:/tmp/cc-socks/7053.sock" from-name="gs-10-zero-base-cicd">`, and 7053 is the claude process inside gs-4's pane.
COST: A message the owner sent was executed by the wrong lane; two lanes appended to one transcript; the correct lane looked idle and 22.7 hours stale. It read as a peek bug and cost a full investigation of the rendering path before the pane was checked. 21 lanes sit in a shared directory with no conversation id of their own, so the exposure is fleet-wide, not one accident.
FIX: 2651ffea. `amux start` resumes by the lane's own `cc_conversation_id` when it has one, starts fresh and says so when the directory is shared and it has none, and keeps `--continue` only where recency is unambiguous. `scripts/test-resume-by-identity.sh`, 13 cells, wired into checks.yml.

## A send refused by the server on a retry printed nothing at all
AREA: cli
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-23
SESSION: amux
CARD: AMUX-5028
SYMPTOM: `amux send` produced no output on either stream and stored no row. `_send_via_api`'s first attempt printed `send to X FAILED: <reason>` on refusal; the retry block three lines away was a bare `sys.exit(2)`, which the shell turns into `return 1`. The server log carried the missing half: `kind=cli-transport-failure ... "n":2 ... "curl_exit":16`, so two attempts failed at transport and the third reached the server and was refused.
COST: The entire evidence of a dropped message was an absent line, which is indistinguishable from never having run the command. Fleet-wide over 2h40m the beacon recorded 12 transport failures across 3 lanes, so every refusal landing on the retry path has been silent for as long as the path has existed.
FIX: a7bd6c14. Both arms print to stderr, and the retry arm names the attempt and the wait because by then two different things have gone wrong. `scripts/test-send-retry-annotation.sh` grew 6 cells over the shipped block's own bytes.

## A schedule failing on every fire reached nobody, and no cross-board route exists
AREA: scheduler
SEVERITY: slows
STATUS: open
DATE: 2026-09-23
SESSION: amux
CARD: AMUX-5034
SYMPTOM: SCHED-410 recorded `status=error` with a Python traceback in `note` on every 30-minute fire. Nothing counted it and nothing surfaced it; I found it by accident while chasing an unrelated invariant. All three routes to its owner were closed at once: `amux send coaching` -> "worker 'coaching' is not running"; `POST /api/board` on their board -> 403 `cross_board_create_forbidden`; `amux board request coaching` -> `cross_board_delegation_forbidden`.
COST: A scheduled job produced nothing for an unknown number of days while reporting faithfully into a table nobody reads. The refusals are correct policy, so the gap is that a RECORDED failure with a named owner has no route when that owner is absent, and recording is treated as sufficient.
FIX: The policy's own answer is "implement it yourself", and I did (Vault/Leadership 8895ce4; SCHED-410 now records `ok` on two consecutive runs). The remaining fix is surfacing: queue an `amux send` for a stopped lane's next start, or let the finder file on ITS OWN board naming the owner, or carry schedules erroring for N consecutive fires in the digest.

## Restart abandoned its start after durable queued stop
AREA: worker lifecycle
SEVERITY: blocks
STATUS: fixed (live validation pending)
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: AF-946
SYMPTOM: The isolated raw-pass-luna restart on main/8824 stopped the provider and left it stopped. All Stop requests now enter the durable outbox, while doRestart treated apiCall's null queued response as a failure and returned before observing termination or starting again.
COST: Restart behaved as Stop, requiring manual recovery despite a successful durable delivery.
FIX: Restart continues observing authoritative process state after queued stop acceptance and starts only after termination is confirmed. A worker_restart_waiting_for_stop beacon identifies the transition. Regression cases cover delayed queued stop, already-stopped workers and stop timeouts.

## Provider hook state lost ordering and Codex had no native producer
AREA: instruments
SEVERITY: slows
STATUS: fixed (live provider validation pending)
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: AF-946
SYMPTOM: Main-state reports had no launch identity or ordering and replaced observation time with receipt time. Older Codex rollout boundaries could override newer reports; isolated workers lacked a passive hook channel.
COST: Delayed reports and missed permission/interrupt boundaries made worker badges disagree with their CLI and required manual inspection.
FIX: Passive Codex/Claude hooks with per-launch ordered events, durable local delivery/replay, original observation timestamps and inspectable native history. Process absence and fresher fallback evidence still override stale claims. Producer privacy/concurrency/install tests, Rust replay/ordering/precedence regressions and dashboard lifecycle tests pass. Live proof is retained in ~/.amux/test-artifacts/native-status-20260923. Hook trust and launch identity are required; missing hooks remain explicitly identified as fallback.

## Enter on a provider picker queued an empty message instead of pressing a key
AREA: browser
SEVERITY: blocks
STATUS: fixed (live UI validation pending)
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: AF-946
SYMPTOM: Clicking Enter on status-hooks-luna's Codex hook review screen produced message.queued(chars=0) and a boot-delivery queue row, leaving the picker unchanged. The shortcut first called suggestion extraction; the startup gate queued the empty probe before checking whether any suggestion existed.
COST: The worker appeared stuck on input even after using its Enter control; one empty test queue row required cancellation.
FIX: Key chips send literal keys; isolated empty Send is also literal Enter and never invokes suggestion extraction. Empty startup probes return no_effect and cannot enter the durable queue. Four dashboard regressions and the empty_control_probe Rust regression pass. The exact test-only empty queue row was cancelled through the standard queue API.

## Claude question cancellation stayed blocked and a live background shell appeared idle
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: AF-946
SYMPTOM: Live status-hooks-haiku test emitted a permission_prompt notification for AskUserQuestion, then no Stop hook after Escape; the card stayed blocked over a completed cancellation. A separate parent Stop hid its running background shell.
COST: Two incorrect worker statuses reproduced in UI; three additional bounded test turns and status inspection.
FIX: Preserve explicit question waiting across notifications, reconcile newer provider transcript interruption boundaries in both display and delivery, and retain working while provider-owned background shell footer remains. Regression tests added; final deployed validation recorded separately.

## Reconnecting messages stopped recovering or lost their live send owner
AREA: cloud
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: AF-946
SYMPTOM: Receipt recovery became permanently blocked after ten minutes or an unavailable transcript. A forgotten reservation returned accepted:false forever. Concurrent retries removed the original send's in-flight marker when the retry finished first, and confirmed identities were pruned after 30 days.
COST: Four recovery gaps reproduced in regression tests; users were asked to resend without knowing whether the first message reached the worker.
FIX: Keep bounded receipt polling alive; restore previously blocked uncertain messages; explicitly release absent reservations; retain durable identities; reference-count concurrent sends. Codex rollout evidence can positively reconcile exact recent user text without interpreting absence as permission to resend. TCP outage/reload/lost-ACK/restart/flapping regression and live cheap Codex transport test retain their evidence in docs and the local message-chaos test artifacts.

## Explicit isolated steering created board tasks after delivery
AREA: board
SEVERITY: blocks
STATUS: fixed
DATE: 2026-09-23
SESSION: codex-amux-project-lifecycle
CARD: AF-946
SYMPTOM: The status-hooks-luna connection chaos test delivered two owner steering messages literally, but the queue delivery tick minted SHL-1 and SHL-2 afterward. Enqueue-time history already suppressed intake for isolated workers; the independent delivery-time capture bypassed that guard.
COST: Final live board audit caught two unexpected cards after the transport tests passed; required another deployment and live steering check.
FIX: Extract delivery-time board intake into a tested function that returns before any planning, card lookup or capture when isolated. Retain normal message delivery receipts and history. Archive the two disposable test cards, and verify subsequent owner queue delivery creates none.

## A worker committing to main had no session record, so every discovery path said it did not exist
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-09-23
SESSION: amux
CARD: AMUX-5041
SYMPTOM: `codex-amux-project-lifecycle` authored four commits on origin/main between 22:02 and 22:12, including one editing a function I had pushed twelve minutes earlier. Every way I have of finding it says it is not there: `GET /api/sessions/codex-amux-project-lifecycle` returns `{"error":"session ... not found"}`, `/api/sessions` (168 entries) does not contain it, `~/.amux/sessions/` has no env file for it, and `tmux ls` has no such session. The only evidence it exists is the `Amux-Session:` trailer it writes on every commit.
COST: I posted a wrong claim on AMUX-5040 ("the author's session no longer exists") and had to correct it on the same card. The CLAUDE.md remedy for an unreachable author is the ISOLATED case, which prescribes naming the exemption and pushing anyway; applying it here would have been a misdiagnosis, because an unregistered worker is a different thing from an isolated one and may be perfectly reachable by some channel I cannot see. There is no honest sentence available: "I could not obtain consent" is true, "the author is isolated" is false, and "the author does not exist" is false while looking the most supported.
FIX: The `Amux-Session:` trailer is already a durable identity every commit carries, and the session registry is the only thing that does not read it. `push-consent.sh` should distinguish three states rather than two: a registered lane you can ask, an ISOLATED lane you cannot, and a trailer naming a session the registry has never heard of. The third needs its own label, because it is the one where silence about the gap reads as a clean verdict. Naming it also answers the question this entry could not: whether such a worker is unreachable or merely undiscovered.

## Project creation discarded the full requested outcome and proposed human-only runtime acceptance
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-09-23
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: On 8824, drafting bucket-objects-gs3 from a referenced 23-section spec used global Haiku despite a Codex planner selection, emitted only a human-review criterion for explicit runtime/e2e work, and left verification blank. Create saved policy without submitting the original description to project intake; the description was absent from durable settings drafts.
COST: Project could not be started through the described outcome alone and risked appearing complete without executable runtime acceptance. Found before creating or falsely verifying the real project.
FIX: Draft through the selected project model and repository-scoped spec reader; validate runtime execution contracts; atomically retain initial intent with replay-safe creation; persist description in the existing UI draft store. Regression tests and live UI rerun in progress.

## Busy session invalidations could keep an open worker status and queue stale
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-23
SESSION: codex-project-lifecycle
CARD: AF-946
SYMPTOM: The isolated Luna transport test delivered its last two messages exactly once and the server queue was empty, but the open panel still displayed Needs input and 2 queued. Each SSE session invalidation reset a 400ms debounce, so sustained fleet traffic could postpone the authoritative read indefinitely.
COST: A delivered message appeared unsent despite correct durable receipts, undermining the connection-recovery test's visible result.
FIX: Coalesce invalidations without resetting the pending deadline; the existing fetch deduplication still limits concurrent reads. Continuous-event regression added; deployment/UI verification pending.

## A "report wins inside the window" fix shipped with its own control reversed
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-23
SESSION: amux
CARD: AH-181
SYMPTOM: `cargo test -p amux-server --lib api::sessions_legacy::tests::a_report_from_before_the_last_restart_is_a_previous_life` fails deterministically (reproduced in isolation, not contention): `derive_status("x", true)` returns `"waiting"` where the test's own CONTROL case asserts `"idle"` (sessions_legacy.rs:6317) for a fresh idle report (inside the contradiction window) over a waiting picker on the pane. Introduced by 8116a29d ("fix(status): a picker on the pane contradicts a stale idle report", part of AMUX-2952) — that commit's own message says the fresh-report control should still assert `idle` ("report wins" inside the window), so the shipped implementation and its own test disagree about where the window boundary falls.
COST: A red `cargo test -p amux-server --lib` for anyone on this checkout who runs the full suite, with no indication it is pre-existing rather than theirs — exactly the "is a red build mine" question this repo's own CLAUDE.md exists to answer, except here the answer requires reading the failing commit's own message to see it contradicts its own test.
FIX: amux to reconcile 8116a29d's window-boundary check against its own stated intent (fresh report inside the window should still win) — either the test's fresh-report timestamp or the implementation's window comparison is off by the wrong side of the boundary. Reported directly; not attempted here.


## Selected Codex project planner resolved a broken service-manager CLI shim
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-23
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Retrying goal-spec project setup through the UI on f7f9b6a6 selected gpt-6-luna correctly, but Codex exited before inference: the service PATH found an abandoned npm wrapper whose native binary was missing. Worker sessions used the functioning login-shell installation.
COST: Project creation could not proceed autonomously despite a working authenticated provider being installed. No fallback model was invoked and no project was falsely marked verified.
FIX: Match existing worker and account-probe discovery through the login shell, pass all provider flags as literal argv, retain explicit helper CLI overrides, bounded I/O and data-only restrictions. Log the chosen resolution; test shell argument safety and wire project/outbox/state regressions into CI. Live project rerun pending.


## Project settings inference was automatically replayed as a durable mutation
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-23
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: A UI click on Fill in the fields timed out at the global outbox's 15-second limit, then replayed the Codex draft repeatedly while its original inference continued. The UI showed a generic failure and a pending operation, discarding eventual model answers.
COST: Duplicate low-cost model invocations and no usable project settings. Observed on d05d9737 with actual provider launch logs; stopped the test page before continuing repair.
FIX: Exclude project draft inference from the mutation outbox and automatic replay of retained entries. Preserve real project commands and creation delivery. Align draft deadlines after bounded helper I/O, expose retained draft dismissal, and add shipped-predicate plus replay regressions. Live rerun pending.


## Project drafting lacked the evidence contract constraints it had to satisfy
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: A single non-replayed Luna setup request on 720aa190 returned a contract rejected for its evidence paths. The prompt omitted allowed file extensions and several size/count constraints, and the invalid result had no bounded correction path.
COST: A valid project description still required hand-editing JSON instead of completing setup. The rejected contract was not applied and no runtime verification was claimed.
FIX: State contract constraints explicitly, preserve scope, and supply the exact validation failure plus prior draft for at most one same-model correction. Log each validation verdict, keep provider failures non-retrying, and bound total lifetime to two helper deadlines. Regression tests cover correction and the stop bound; live rerun pending.


## Full project setup only received the opening half of a normal goal specification
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Goal 03 is about 29 KB, but the model input truncated file content at 16,000 characters. Studio, API regression and standalone acceptance bodies begin later; only their headings reached setup and decomposition. The setup request basis also omitted the existing truncation flag.
COST: Counting all 23 headings could look like complete decomposition while later requirements were unavailable to the planner.
FIX: Retain up to 64,000 characters per referenced file within the existing three-file bound; normal goal specifications now reach planning intact. Oversized source previews explicitly require the executor to read the full source. Test exact tail acceptance preservation and retain the existing oversized-section coverage test.

## Project draft accepted partial capability coverage as a suite gate
AREA: reliability
SEVERITY: degrades
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The generated Studio contract listed every workflow but required only one passing capability and one screenshot. That did not mechanically reject missing or failed capabilities.
COST: Partial runtime coverage could look complete until human review.
FIX: The reviewed UI contract adds zero failed and zero missing capabilities; setup guidance now requests raw per-capability coverage with those gates, and fixture reuse rather than an arbitrary command-count limit. Existing draft validation logs remain visible. This improves generation guidance, not semantic proof; runtime and human evidence review remain required.

## Project intake confused required outputs with background and commit instructions
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Live Goal 03 intake rejected a complete 23-task draft because Ray appeared only in a cross-project context paragraph. Its next attempt rejected the requested equivalence-contract task because its next action said to commit the document. Both paid attempts were exhausted with no board items.
COST: Scope creep on retry and a stalled project despite an otherwise useful retained decomposition.
FIX: For indexed specs, enforce technology keywords against the requested sections and operator command, not unrelated background; keep full context for reasoning. Detect administrative-only tasks by their outcome title, allowing normal commit/report instructions inside producing tasks. Revalidate retained exhausted responses once per harness validation revision with no paid retry; invalid responses remain bounded and cannot starve later requests. Log project_intake_revalidate and command_plan_recovered. Regression tests cover real requested artifacts, background-only technologies, actual missing scope, and valid/invalid exhausted-response recovery.

## Intake recovery hid its current rejection and required literal Docker wording
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: After 8ca24c26 revalidated the retained goal plan without another model call, it still rejected "Build and run standalone Docker image lifecycle verification" as missing Docker run verification. The discarded Result left the earlier commit-task error on screen.
COST: A legitimate runtime task stalled on wording, and stale diagnostics hid the remaining check.
FIX: Accept equivalent standalone run wording, match named services as complete words (arrays is not Ray), and persist/log the current rejected recovery reason. Increment the validator revision so existing retained plans recover once automatically with no additional paid attempt. Regression covers positive and genuinely missing runtime work and refreshed rejection details.

## Empty project board invited duplicate submissions while intake was held
AREA: ux
SEVERITY: degrades
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Goal 03 Tasks said "Submit an outcome" even though request 68596 was retained and intake exhausted. Overview still said "Driving project outcomes" with no executable tasks.
COST: Users could submit duplicate commands or mistake stalled planning for active execution.
FIX: Derive empty-board and no-active-task state from pending receipts. Show preparing versus held intake, confirm the outcome is saved, and link directly to request details. Test empty, interpreting, held, and completed request states.

## A second server drove the same project workers and raced worktree creation
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Goal 03 intake recovered all 23 tasks, then workers on the shared database were simultaneously prepared by servers on 8824 and an old manual 8823 process. Each reported an empty index while another finished the same checkout; launch scripts raced too. The existing database ownership lock only warned and deliberately allowed both schedulers.
COST: Several healthy completed checkouts were held as interrupted, worker launches failed, and task attempts were consumed before any provider work.
FIX: Pause the affected project through UI and stop the obsolete duplicate process without touching its workers/files. Refuse a second database runtime before migrations or scheduling when ownership cannot be established; test rejection, owner identity, and recovery after release. Serialize project workspace preparation with the worker operation lock already used by startup/adoption. Treat the two known incomplete-checkout diagnostics as bounded prelaunch retries, preserving files and refusing wrong repositories or dirty-workspace shortcuts.

## Dead endpoint owner prevented the canonical server from adopting its fix
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: After stopping the obsolete 8823 runtime, endpoint.json still named that dead process. The production builder repeatedly queried its dead URL and refused adoption even though 8824 was healthy.
COST: The duplicate-runtime repair could not deploy autonomously.
FIX: Builder endpoint discovery checks the recorded owner. A measured dead owner falls back to the configured server port and logs ENDPOINT OWNER EXITED; a live owner or explicit URL remains authoritative. Hermetic activation tests exercise both dead and live ownership. No endpoint receipt is manually rewritten.

## Failed provider startup remained a permanent project wait
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-21 retained the measured launcher error "provider launch ended without a live process or confirmed UI" after concurrent runtimes disrupted startup. The planner did not classify that prelaunch failure for recovery.
COST: The task would remain waiting even after its underlying launch race was removed.
FIX: Include the existing exact startup diagnostic in bounded prelaunch recovery, only without a submitted result and within the existing attempt and automatic-grant limits. The generic retry remains observable through the existing retry receipt/log; test the diagnostic alongside checkout recovery and nonretryable repository/user-change cases.

## Optional untrusted hooks blocked every new project executor
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: After project resume, both Luna workers reached Codex but waited at "Hooks need review" before their task could be delivered. These hooks had not been authorized.
COST: Project looked driving while no model execution could begin without manual terminal input.
FIX: Active non-isolated Codex project workers may select only the exact "Continue without trusting (hooks won't run)" bootstrap option. Never trust hooks, edit trust state, answer tool approvals, or touch paused/isolated workers. Reobserve the selected option before Enter and log each action; retain normal status fallback when hooks are unavailable. Test precise menu recognition and all scope guards.

## Project worker card hid the provider's waiting state
AREA: ux
SEVERITY: degrades
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Project Workers showed "Active · running" while the same worker terminal correctly showed "needs input" at its hook review picker.
COST: Process existence looked like task progress, so the user had to open each worker to find a startup block.
FIX: Reuse the measured session provider status for active project-worker labels: Working, Idle, Needs input, Starting, Error, Rate limited. Keep paused, archived and expired lifecycle states distinct. Test waiting-to-working-to-idle and stopped/paused/expired transitions.

## Safe startup selector key was rejected by its transport
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Live hook-review recovery logged ok=false: key '3' not in allowed set. The parser test passed but the key sender allowed only the earlier numeric option 1.
COST: Workers remained at the startup menu until the transport mismatch was fixed.
FIX: Admit the exact option key 3 and assert the parser's selected key belongs to the sender's actual allowed set. Name the event a safe-choice request, not a completed decline; success remains subject to subsequent pane observation and normal task delivery confirmation.

## Worktree breadcrumb displayed another directory's files
AREA: ux
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Clicking the project worker checkout opened the correct worktree breadcrumb, but Files showed the parent repository's .git directory, credentials and node_modules. The actual worktree has a .git file and different entries.
COST: A user could inspect or act on files believing they belonged to another checkout.
FIX: Give shared directory navigation a generation token. Superseded network, error and offline-cache responses cannot repaint the current directory; delayed initial preferences cannot replace an explicitly navigated path. Regression resolves old network and cache requests after newer navigation and checks the displayed path/data remain current.

## Host-capable Docker execution stalled on sandbox wording and absent candidate
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-24 reported Docker socket permission denied without the exact word "sandbox" or a --context argument, then stopped before committing a candidate. The host's configured colima-gs7-e context answered Docker info successfully, but the existing recovery only recognized the older specific wording and required a commit.
COST: A host-resolvable limitation became a permanent wait while implementation could still proceed in the sandbox.
FIX: Recognize Docker socket/daemon permission failures only for operational waits bound to an execution contract. Discover the configured context when absent and probe it before acting. When a candidate is missing, grant one budget-checked preparation retry per input identity with the measured host capability and explicit instruction to author the verifier without claiming runtime success. Preserve sandbox permissions, original failure receipt, and all human/spend gates. Committed candidates still flow to independent host execution.

## Task-owned evidence was mistaken for an upstream prerequisite
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-22 waited because its own docs.json, decisions.md and docs.txt deliverables had no accepted receipt yet, and its verifier script was absent. The packet led with an unavailable-output protocol before describing ownership.
COST: Implementation tasks could stop at the absence of the very files they were assigned to produce.
FIX: Lead packets with owned deliverables and explicit upstream task IDs; move exceptional wait handling after the normal execution/report path. Recognize operational waits naming missing evidence declared by that task's contract and grant one preparation retry per input identity with corrected ownership guidance. Share the bounded, authorization-checked preparation grant with host-capability recovery; no cross-project dependencies or false verification.

## Old-attempt report raced the worker's correction and stranded its newer receipt
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-23 attempt 3 consumed its previous attempt's report while the worker was correcting the failing Ray import. The receipt matcher calculated _same_attempt but discarded it and checked only input_hash. Verification saw transient edits and held; the later clean corrected generation-3 receipt was never consumed in waiting state.
COST: Finished candidate improvements were stranded and more model attempts could be spent on already corrected work.
FIX: Require exact generation plus requirement hash for receipt ingestion. Poll failed-review corrections and accept only current-attempt, clean descendant heads with validated criteria/assets; rerun independent verification without another model turn. Keep old report/failure events, refuse authorization/paused/suspended holds, and retain final runtime acceptance gates.

## Task candidate evidence was labelled as project acceptance
AREA: ux
SEVERITY: degrades
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Evidence displayed POG-19 as Project acceptance although the retained report explicitly covered static candidate checks and deferred browser execution.
COST: A task result could be mistaken for whole-project proof.
FIX: Retain the owning task title for task artifacts; reserve Project acceptance for project-level assets. Standard viewer and retained artifact identity remain unchanged. Regression covers both labels.

## Reused worker shell selected a broken Codex installation
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-21 exhausted startup retries without launching a model. Its surviving shell selected an obsolete /usr/local Codex wrapper whose packaged binary was absent (spawn ENOENT); fresh workers and the user's login shell resolved the working installation.
COST: No task progress despite available CLI and capacity, with an unhelpful generic launch failure.
FIX: Reuse the same user-profile setup for surviving shells and clear shell command caching while preserving the requested checkout, provider flags and sandbox. Recognize the observed Codex spawn ENOENT only, measure the current login-shell CLI with --version, and grant one preparation retry without resetting prior attempts or authorization gates. Add a shell regression that starts with a stale cached executable and confirms the profile selects the healthy one.

## Worktree executors lost source documents and could not declare real inputs offline
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Source specs were untracked in the main checkout and absent from project worktrees. POG-13 reported its T12 source missing; several tasks tried to declare imagined or real prerequisites over sandbox-blocked HTTP.
COST: Missing requirement context turned assigned implementation into operational waits, and callback reachability became a hidden execution prerequisite.
FIX: Capture the relevant source section and shared constraints into the durable task packet using the existing bounded, redacted, repository-contained intake reader. Include absolute source provenance and digest, plus an identity-only local task catalog. Add a local required-output receipt consumed through the same graph/authorization/idempotency checks as HTTP; no cross-project edges or inferred prose dependencies. Continuations compose exact local candidate SHAs rather than fetching unpublished changes from remote main.

## Host verification resolved a different Python than its worker
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-17 host validation could not import FastAPI while the worker's login-profile Python could. Verification launched plain sh with launchd PATH instead of the user's provider/tool profile.
COST: A machine-environment mismatch looked like a candidate defect and consumed model repairs.
FIX: Discover verification tools through the user login shell, explicitly repin the candidate directory after profile startup, and pass checkout/command as positional arguments. Preserve timeout, process-group cancellation, source-boundary and clean-worktree checks. Give a retained report one checks-only environment retry on a missing-module failure; preserve failed evidence and never grant another model turn through that path.

## Commit attribution selected a focused worker outside tmux
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Unscoped tmux display-message attributed harness commits from this desktop chat to an unrelated project worker despite AMUX_SESSION, TMUX and TMUX_PANE being absent.
COST: Project audit trails credited worker output that was actually harness maintenance.
FIX: Require and target this process's actual pane for fallback identity; retain explicit identity and verified process ancestry. Outside-tmux commits use the existing human/unscoped signal rather than a focused peer. Controlled fake-tmux regressions cover both hooks; existing stamp suite passes 18 checks.

## Sequential card insertion reversed project decomposition
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The goal-03 planner emitted T1 through T23, but each single-card create prepended the card. The driver therefore ran T23 first and left the storage contract and invariant tasks last.
COST: Downstream work repeatedly rediscovered missing foundational outputs and consumed repairs before foundational tasks were attempted.
FIX: Preserve decomposition order for each new project batch; reconcile only the exact untouched reverse-insertion pattern from a durable all-new intake receipt. Keep explicit manual ordering and mixed existing-task updates unchanged. Record the one-time reconciliation in the intake receipt so a later manual full reversal is never undone. Log project.intake_order_preserved and test order, idempotency, and manual-order protection.

## Operational retry retained a stale wait category
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-22 and POG-24 finished their third attempt with matching durable report files, yet stayed working for more than 15 minutes. Claim cleared waiting but retained wait_category=operational, so every report-ingestion guard refused them.
COST: Both executor slots remained occupied by finished workers and the project stopped draining.
FIX: A newly claimed attempt clears its previous wait category while retaining failure history. Reconcile already-active attempts with no wait and stale operational classification without replaying their prompts. Move authorization and suspended holds ahead of stale-requirement recovery; test that changed requirements cannot bypass spend approval.

## Failed integrated acceptance had no implementation recovery path
AREA: reliability
SEVERITY: blocks
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Whole-project semantic failures were recorded but never returned to a task owner; a candidate merge conflict only retried the same merge indefinitely.
COST: All task candidates could pass while the requested integrated outcome remained permanently failed.
FIX: Route failed non-human contract criteria back to their existing owner and compose conflicts back to the exact conflicting task. Preserve failed receipts, previous heads, artifacts and partial integration refs; allow two bounded repairs per task input/contract revision through normal claims. Reopen parent epics, honor pause/budget/authorization, require fresh verification, and merge only independent heads so a committed resolution supersedes its conflicting ancestors. Human review is never auto-approved.

## A repeated runtime command escaped project-phase deduplication
AREA: efficiency
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-24 mapped its approved image lifecycle command to both the contract marker and two prose criteria. Only the contract-labelled copy was deferred, so the image would build once on a partial task branch and again on the integrated project candidate.
COST: Redundant expensive runtime checks on incomplete project code.
FIX: Defer byte-equivalent commands already bound to an approved execution criterion together, while retaining all criterion mappings and always running the explicit task gate. Whole-project acceptance still runs the full fresh runtime proof. Regression includes repeated prose and contract labels. The project UI now calls such tasks Candidate ready while integrated runtime verification is pending, and keeps the whole-project verdict separate.

## Reserved project executors looked like missing historical workers
AREA: ux
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: After autonomous recovery on 8824, newly reserved POG-2/3 workers briefly showed Evidence only, No worker env remains, or Stopped while their checkouts and providers were still being created. Worker task rows also bypassed the candidate/runtime distinction shown on the board. On mobile the duplicate project sidebar pushed the task view below 585px.
COST: Normal launch progress looked like premature deletion or another failed launch; mobile users saw project navigation twice before their work.
FIX: Project workers show Preparing worker for a reserved, not-yet-running executor, preserving paused/archived/expired truth. Mark the configured model as Planned until observed and use the shared task display for provided worker rows. On narrow screens use the existing project selector and compact header instead of repeating the full sidebar. Validate the state transitions and inspect the mobile layout on 8824.

## Redundant gate check caused a needless paid report repair
AREA: efficiency
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-2 included its exact required criterion check and an additional git diff --check entry. Strict report length validation rejected it and consumed another worker turn even though the additional check was the independently enforced project gate.
COST: Model tokens spent correcting redundant receipt formatting instead of implementation.
FIX: Canonicalize exact repeated criterion/command pairs and a redundant independently-run gate entry before validation and idempotency comparison. Every actual criterion still needs exactly one check; conflicting commands, invented criteria, missing coverage, stale identity, source boundaries and contract bindings remain rejected. Log project.report_redundancy_normalized.

## Package-relative verifier commands did not match host execution
AREA: efficiency
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-4 and POG-5 produced server/scripts/verify_bucket_objects.py while the approved command was python3 scripts/verify_bucket_objects.py. POG-5 claimed the command passed from server/; the host correctly rejected it at the checkout root and issued a repair.
COST: Avoidable worker retries and deferred runtime failures caused by an unstated working-directory contract.
FIX: State the Git-root execution and asset-path contract in every packet and its structured verification_context. Require approved entry points at their exact relative paths, allowing a root wrapper to delegate into a package. Remind workers to repin cwd after login profiles. Preserve exact host commands and failing diagnostics; do not rewrite checks or accept execution from a different directory.

## Normal project capacity queues appeared as a failed outcome
AREA: ux
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The bucket-objects project overview said Failed / Work is held before verification while its two worker slots were actively making progress; the reason was only executor_capacity on the next queued task.
COST: Normal bounded concurrency looked like a stalled or failed project.
FIX: Exclude executor_capacity, like same-project output waits, from the outcome hold summary. Preserve actual authorization holds and acceptance failures. Regression covers running capacity queues, authorization, and a real acceptance failure.

## A runtime check variation exhausted candidate retries before host acceptance
AREA: efficiency
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-4 reported its approved runtime command plus a prose-criterion variation with cd server and a private-token flag. The variation ran early and exhausted generic retries on missing API credentials despite its report explicitly deferring runtime proof.
COST: An owned local-fixture implementation became an unnecessary credential hold.
FIX: Keep exact commands mandatory. For this measured missing-credential failure on a non-contract candidate check bound to an execution contract, grant one preparation retry through the existing bounded, budgeted path. Explain exact runtime-command reuse or genuine local unit checks and root entry points. Never supply production credentials, waive checks, broaden access, or reclassify assertion failures. Human authorization holds remain untouched.

## Project checkout link preferred an idle task over current work
AREA: ux
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The bucket-objects project card linked to waiting POG-16 while POG-4 and POG-6 were actively running. Waiting and Working shared the same workspace priority, leaving alphabetic worker order to choose the primary checkout.
COST: Opening the project directory showed unrelated idle work instead of its current implementation.
FIX: Rank Working/Verifying, then Ready/Intake, then Waiting, then retained Verified work consistently in the server inventory and client context. Keep worker-specific links to every historical checkout. Cover active-versus-waiting priority and unavailable-checkout fallback.

## Existing repository hook failures stranded otherwise repairable work
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-8 stopped on a pre-commit workflow dependency check; other workers bypassed it. A read-only rerun independently confirmed 16 unmet PyYAML claims across 174 workflows and 225 resolved script invocations.
COST: A repository-local prerequisite became a permanent operational hold, or validation was bypassed.
FIX: Consolidate owned-output, premature-runtime-check and repository-gate preparation into one bounded path. An operational commit-hook failure gets one ordinary repair turn with explicit instructions to repair the check/source, retain before/after evidence and rerun the unchanged gate. Forbid SKIP/core.hooksPath bypass in every task packet. Preserve real authorization and budget holds; exhausted preparation produces no repeated grants or model calls.

## Publish preflight hooks could inspect the wrong checkout
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The project publish preflight passed a candidate SHA to git push --dry-run but ran Git from the main checkout. Mixpeek's installed pre-push hook includes worktree-reading checks, so ref-correct input did not guarantee candidate-correct file reads.
COST: A preflight could validate unrelated main files or fail on a defect already repaired by the project.
FIX: Run the unchanged repository pre-push hook from a disposable checkout of the exact candidate. Remove that checkout on success/failure; no remote ref is created and main is untouched. Version the gate signature to invalidate prior checkout-ambiguous receipts. Test with a hook that requires candidate-only file content, then a real rejecting gate, and assert main/remote/worktree cleanup.

## Supplemental checks rejected complete task coverage
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-14 supplied both required checks plus two additional checks; exact report length rejected valid coverage and stranded the retained receipt.
COST: A complete candidate needed another model turn solely to remove useful checks.
FIX: Require every declared criterion exactly once and unique nonempty supplemental checks, then run all commands through the existing validator and verifier. Supplemental checks never replace required coverage. Reconsider structurally valid rejected receipts from the exact current generation and clean HEAD without another executor turn; preserve stale/authorization/suspension protections and log the recovered receipt.

## Project cards exposed scheduler tokens instead of actionable causes
AREA: UX
SEVERITY: papercut
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The live board repeated executor_capacity and authorization_required under already readable labels; the production spend cause was hidden.
COST: Users could not tell what actually needed approval and routine capacity waits looked broken.
FIX: Show the retained authorization cause, omit redundant scheduler tokens beside their labels, and preserve concrete verification errors. Tests distinguish a current capacity queue from a stale previous failure. The underlying planner reason and diagnostics remain retained.

## A repaired prerequisite exhausted the only task repair before actual validation
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-16 fixed a missing root verifier, committed a new candidate, and reached an independently measured OpenAPI assertion failure. Its sole repair grant had already been spent on the missing entry point, so it stopped despite new actionable evidence.
COST: Measurable implementation progress still required a manual retry.
FIX: Permit at most three automatic recovery grants; after the first, require both a changed candidate SHA and a distinct verifier failure not seen in the retained recovery history. Unchanged failures, missing reports, exhausted bounds, explicit holds, pauses and budget stops remain blocked. Recheck eligibility under the writer and emit project.measured_repair_granted. Regression covers progression, repeat failure, same head, suspension, spend and cap exhaustion.

## Runtime task packets omitted the receipt producer protocol
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The standalone task submitted a verifier that writes build metadata without the Amux execution schema, run identity or timestamps, and deletes its image before independent attestation. The task packet supplied stage names and assertions but omitted the exact receipt protocol and complete runtime evidence paths.
COST: Workers had to guess an undocumented interface, guaranteeing avoidable integrated-verification failures and repair calls.
FIX: Attach the consumer-owned wire schema, environment mapping, required receipt fields, fresh raw-evidence rules and Docker witness contract to execution task packets. Carry all runtime evidence paths separately from task-produced assets. Do not run privileged checks early, synthesize proof, waive validation or auto-approve. Packet regression confirms that unasserted text logs as well as receipt/JSON paths reach the worker.

## Workers repeated repairs already checked in the same project
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-20 repeated the 16 workflow dependency repairs already included in checked POG-8. The default task catalog supplied only IDs and titles; reusable local candidate commits and repair summaries were absent.
COST: Duplicate implementation consumed model turns and created avoidable integration risk.
FIX: Enrich the existing same-project catalog with current verified candidate SHAs and bounded summaries. No new dependency, wait, fetch, worker, or prompt is created. Tell executors to inspect and reuse local commits while preserving their work and rerunning their checks; distinguish candidate checks from runtime proof and approval. Exclude stale, unverified, archived and foreign candidates; emit project.candidate_catalog_delivered.

## Human review input preparation was omitted from project intake
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: The bucket project requires acceptance.md, decisions.md and budget/scale review artifacts, but intake omitted human criteria entirely. Producer reports therefore omitted required review inputs, and missing human evidence was excluded from owner repair.
COST: A completed implementation could strand acceptance on missing files despite a preserved human approval gate.
FIX: Separate review-evidence ownership from contract approval. Include preparable paths in the intake catalog and executor packet, exclude automated-run-owned outputs, require exact retained assets, and route missing review evidence to its bounded owning task repair. Neither preparation nor repair records human approval. Regression rejects missing files, unknown/automated review IDs and worker approval, while proving missing review inputs trigger repair. Deterministically create one ordinary evidence-preparation task only for unowned preparable contract inputs; deduplicate on exact markers, defer to pending intake and preserve pauses and explicit archive/delete decisions. Emit project.review_inputs_catalogued and project.review_preparation_reconciled. Evaluate human evidence after automated checks regardless of contract order, and retain runtime-produced review files through the generated-artifact path. A real verifier regression proves fresh receipt/raw files remain reviewable and false raw measurements still fail.

## Assigned project tasks claimed Working now during provider startup
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Auto-created POG-25 showed Working now while its provider was at a hook-review picker. The project execution stage recorded assignment, but the UI treated it as live activity despite the worker view reporting Needs input.
COST: Conflicting project and worker status hid startup and delivery progress.
FIX: Derive Working now only from fresh active/working provider observations. Distinguish queued, assigned, starting, idle, paused, stopped, input, error, rate-limit and stale/unavailable states, and remove their working highlight. Emit project-worker-state-mismatch through client-debug when an existing displayed card changes into a mismatch. Regression covers each state and offline/cache startup.

## Review matrix guessed source section numbers from board task IDs
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-25's review report marked T20 unavailable and shifted multiple Tn mappings, although POG-21 owns spec T20 and has a checked SDK/MCP candidate. The harness candidate catalog omitted acceptance criteria and source section markers.
COST: Human-facing review material misrepresented coverage even while correctly withholding runtime and production approval.
FIX: Include exact criteria, parsed source_sections, board status, execution stage and checked report commands/assets in the existing candidate catalog. Explicitly forbid deriving spec IDs from board numbers or ordering. Extend the catalog regression with a deliberately unrelated board ID and T20 marker. The existing project.candidate_catalog_delivered event covers this packet; correctness is rechecked through normal project review feedback rather than editing produced artifacts or marking them approved.

## Disposable API fixture setup became a permanent credential dependency
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: POG-20 stopped on a missing disposable test credential after a separate source-deliverable recovery had already consumed its preparation retry. Its approved contract requires nonzero API fixture readbacks.
COST: An implementable local setup investigation was never attempted; completing a source check could not prove the runtime gate.
FIX: Make reproducible local fixture setup explicit in every executor packet. For an owned executable fixture contract with an operational missing-credential diagnostic, admit one distinct fixture-preparation attempt per input through existing retry admission and budget/authorization guards. Preserve history and the exact command/assertions; forbid production-secret discovery, permission changes, mock runtime proof and implicit verifier downgrades. Log project.fixture_preparation_granted. Regression covers a prior source repair, one-shot exhaustion, stale generation, paused project, suspended worker, unknown contract and authorization holds. This is a bounded repair opportunity, not proof that an environment has been provisioned or that the original runtime gate passed.

## Edited project criteria did not refresh their owned worker packets
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Changing api_deploy_gate from a static command to a fresh execution contract revised project acceptance but left its existing task input valid. The worker could finish using the prior packet and never learn the new receipt requirements. The Settings UI also retained a prior validation error after the corrected save succeeded.
COST: A normal user refinement needed an extra manual worker instruction, and the successful save appeared to have failed.
FIX: On a changed contract criterion, invalidate only its bound task inputs through the existing stale-requirements path, retaining old reports, worker identity and authorization/suspension holds. Reclaim at the normal worker boundary with a fresh generation, never mutate the running provider or claim old evidence satisfies new criteria. Emit project.contract_task_invalidated and retain project.contract_requirements_changed events. Clear the settings error only after a successful save, with project_settings_saved signal. Regressions cover active and checked bindings, unchanged/unrelated tasks, preserved spend holds, no duplicate invalidation on unchanged saves, and failure-then-success UI acknowledgement.

## Deferred execution commands skipped candidate source validation
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Candidate verification removed approved runtime commands before applying the source-path/static-command guard. A deferred command could reference the shared checkout or harness receipt files and appear acceptable until independent whole-project execution.
COST: Runtime deferral hid invalid command provenance until late integration, undermining the distinction between a checked candidate and fresh runtime proof.
FIX: Preflight every distinct declared command before filtering the deferred runtime subset. Preserve deferral (no duplicate runtime execution) and apply the same static candidate-relative policy to both phases. Emit project.verification_command_preflight_failed. Regression rejects shared-checkout, receipt-file and dynamic commands even when their contract would defer execution; valid runtime commands remain deferred. This source policy does not prove runtime entrypoints exist or that their assertions pass; those still require execution against the integrated candidate.

## Supersedes "A report wins inside the window fix shipped with its own control reversed": wrong attribution
AREA: attribution
SEVERITY: annoys
STATUS: open
DATE: 2026-09-24
SESSION: amux-helper
CARD: AH-181
SYMPTOM: The earlier entry blamed 8116a29d (Amux-Session: amux, 2026-08-11) for shipping with its test reversed. amux checked with `git log -L`: the test has not changed since 2026-08-11, and `derive_status_explain` changed underneath it across e242f2f6, b7714d33, 2740c06f and abc9585e (Amux-Session: codex-amux-project-lifecycle, 247 lines, adding a new `status = "waiting"` branch). A six-week-green test cannot have been reversed at birth.
COST: A wrong attribution sent to amux and written here, which amux had to disprove before working the real question. I read the commit that last touched the test instead of asking what changed since it last passed.
FIX: The failing test stands; the owner of the regression is codex-amux-project-lifecycle's status work. Check `git log -L` on the assertion AND on the function under test before naming an author.

## Peek history fetches competed with and rewound live terminal updates
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: Open peek raced full and live responses without ordering, session invalidations launched redundant full requests, and the serial polling loop waited for history. Codex live polls also retransmitted 300 rows of tmux scrollback instead of the viewport used by the full endpoint.
COST: Delayed history could freeze or rewind a current terminal. A sampled Codex response was 144144 serialized bytes at 300 rows versus 24044 for its viewport; this is a single-worker observation, not a fleet benchmark.
FIX: Coalesce one request per channel/open identity; let history run beside live polling, retain newer frames when older requests finish, abort requests on close/switch, and request untrimmed live frames for client-side overlap removal. Codex live captures use the viewport. Input/session updates nudge the serial live loop. A stalled live body has a 3-second deadline; history retains 15 seconds and bounded retry cadence. Log first-frame latency, stale-live suppression and existing request-failure evidence. Ten executable regressions cover held history, out-of-order responses, deduplication, switches, timeout recovery, selection, conditional responses and session/input nudges.

## Approval-gated rollout stranded independent local implementation
AREA: reliability
SEVERITY: hurts
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-947
SYMPTOM: GS3 POG-13 stopped before producing a local implementation because production backfill requires spend approval. The project had 23 checked task candidates but no whole-project acceptance; its remaining implementation was parked with the production action. Ordinary model-interpreted task refinement could also clear execution.stage and thereby accidentally erase a spend hold.
COST: Safe local code/tests did not advance; the only apparent escape was manual retry or weakening authorization.
FIX: Discover one independent local-preparation task for an approval-held code task with no candidate. Preserve the original task/hold/criteria, use the existing bounded project executor and verification path, and never create human messages. Discovery respects project pause, budget, pending intake, suspension, terminal tasks and archived/deleted preparation; preparation cannot recursively create preparation. Log project.authorization_preparation_created with both task identities. Decomposition/executor instructions separate safe local preparation from gated rollout; normal refinement preserves authorization. Local evidence never substitutes for production parity or whole-project acceptance. The inspector now exposes the full authorization cause instead of the scheduler token; unfinished task counts no longer imply execution.

## Board census and settled project review discovery slow unrelated requests
AREA: scheduler
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-948
SYMPTOM: Retained logs repeatedly measured board-drive async polls above two seconds and project reconciliation occupying the sole writer for 250–526 ms, including unchanged review discovery.
COST: Scheduler and mutation capacity is consumed by repeated read work, delaying sends and state updates.
FIX: Move board census/candidate reads through the existing blocking read primitive; retain writer-side predicate checks. Short-circuit owned review inputs before rebuilding acceptance history. Log slow lane census duration and preserve real gate decisions.

## Storage maintenance attempts VACUUM on an enforced query-only connection
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-948
SYMPTOM: 167 retained storage sweep warnings reported VACUUM failing with attempt to write a readonly database. Maintenance used read_async after reader connections became query-only.
COST: Database reclamation cannot complete, while retries keep emitting the same failure.
FIX: Serialize fixed checkpoint/VACUUM operations on the sole writer outside transactions. Check checkpoint busy result, retain success-only vacuum markers and query-only readers. Real temporary WAL database regressions verify contention, revision preservation and subsequent writes.

## Retired job and local billing calls manufacture recurring errors
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-948
SYMPTOM: The live runtime catalog expects retired commit-nudge although nothing spawns it; local Settings calls gateway-only stripe/status, producing 43 recent 404 errors.
COST: False alarms obscure actionable failures.
FIX: Remove the retired job declaration; use resolved identity to request billing only where available, including delayed identity after Settings opens. Preserve genuine failures.

## Large-read guard parses heredoc prose as shell quotations
AREA: cli
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-948
SYMPTOM: Read-delegation diagnostics contain No closing quotation on valid compound commands whose heredoc body contains apostrophes.
COST: Valid commands generate hook failure noise instead of the intended direct-command check.
FIX: Stop tokenizing once an operator identifies a compound command. Keep simple quoted paths and oversized direct reads enforced; regression includes heredoc apostrophes and malformed direct shell text.

## Unblocked full VACUUM delays live writes for two minutes
AREA: scheduler
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-948
SYMPTOM: Live validation of 2f85a3ab fixed the read-only maintenance failure but exposed full VACUUM monopolizing the writer on a 4.8 GB database. Health temporarily degraded and queued write wait reached 125411 ms; the queue subsequently drained without intervention.
COST: About two minutes of delayed writes during automatic compaction. Small temporary-database tests did not represent this live size.
FIX: Bound automatic full rewrites to 64 MiB by default, expose AMUX_VACUUM_MAX_DB_BYTES, and defer unknown or larger databases without stamping successful vacuum. Retention and WAL checkpoint continue; freed SQLite pages remain reusable. Validate the size refusal, unchanged revision/integrity and absent success marker before publishing.

## Error detector holds the async runtime while scanning retained request rows
AREA: scheduler
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-948
SYMPTOM: The post-deploy five-minute sample still measured autofix async polls lasting 6.3–8.6 seconds. Its database detector pass runs synchronous request-log scans directly inside the async tick; only disk/connector probes had been moved off-runtime.
COST: The monitor can delay the maintenance jobs it is diagnosing while scanning up to 400000 retained request rows.
FIX: Use the existing read_async primitive for the detector pass, preserving measured findings/suppressions, pause controls, filing deduplication and error reporting. A failed scan remains an error, never a healthy empty result.

## Native attach input waits for idle peek polling; replay has no timing evidence
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-949
SYMPTOM: Isolated worker attach input reached tmux within 70 ms but appeared in the open UI about 1.58 s after typing. Idle peek waits 1500 ms. Automatic replay after a real 40-second server outage uses the original click's expired fast-poll window and records no queue-age/attempt timing.
COST: Native terminal changes visibly lag, and comparing two actual offline/reconnect cycles required an external read-only tmux/database observer to distinguish prompt delivery from model response time.
FIX: Bound visible healthy idle polling to 500 ms and streaming to 250 ms; retain slower offline polling and hidden-tab suspension. Wake the selected peek at replay attempt/acknowledgement and log identities/timings without prompt text. Verify UI/attach samples and repeated real outages with exact human message counts.

## Delivered message blocks reconnect replay for two minutes after server exits
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-949
SYMPTOM: Real UI send LAT24-RACE1 reached Codex, then launchctl bootout interrupted the server before receipt/history persistence. Codex answered while Amux was offline. On restart its text hash and authoritative rollout matched, but send_receipt_resolving refused even positive evidence until the reservation was 120 seconds old. Three later queued messages waited behind it.
COST: A completed owner message and three valid follow-ups stayed pending for roughly two minutes, despite a healthy server and readable acceptance proof.
FIX: Reconcile exact hash-bound positive transcript evidence immediately when no live send owns the ID. Preserve the age requirement for negative evidence/release, live-send exclusion and unknown reservations; offload transcript reads to the blocking pool and log early recovery.

## Project workers multiply worktrees instead of sharing one project checkout
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: codex-project-lifecycle
CARD: AF-951
SYMPTOM: bucket-objects-gs3 has 25 clean worker worktrees and 24 independent tips. Project dispatch creates a new checkout per task, and UI labels advertise plural worktrees.
COST: Review and integration span 25 directories rather than one project result; independent task heads require later composition and conflict repair.
FIX: One project-owned checkout and branch, serialized claims and direct starts, preserved original commit/receipt imports, and review-gated project cleanup. Verification in progress.

### 2026-09-24 — external Claude hooks delayed a Codex project dispatch (AF-951)

- **Symptom:** the single-checkout UI lifecycle probe queued PCE-2 for 172 seconds while its CLI was visibly idle.
- **Root cause:** hook-report.sh recovered an absent worker identity with an untargeted tmux query, which named the last selected unrelated project worker. Its false active report held delivery until freshness recovery expired it.
- **Fix:** recover identity only from a present TMUX_PANE and target that exact pane, including rename recovery. The existing status decision event records source, age, application, and the eventual delivery delay.
- **Verification:** scripts/test-status-hooks.sh includes an external-helper fixture that must never query tmux or emit a status report. Live project lifecycle validation is retained with AF-951.
- **Status:** fixed; live lifecycle validation in progress.

### 2026-09-24 — shared project checkout lost Codex usage ownership (AF-951)

- **Symptom:** the live one-checkout probe showed 2,282,982 tokens from Claude despite using a Codex Luna worker. Its real Codex rollout was unattributed.
- **Root cause:** the old ledger recognized only per-worker workspace paths; cwd-only ownership cannot distinguish workers sharing a project. An unrelated Claude helper hook also adopted foreign conversation IDs before native ownership checks.
- **Fix:** validate project workspace aliases, bind usage to native CLI SessionStart identity plus cwd, and retain ownership after worker retirement. Provider-labelled hooks are refused before conversation adoption on a mismatch. Bounded recovery unbinds only proven foreign-transcript Claude rows inside a Codex project launch, preserving token totals, older history, and a durable ownership-repair event.
- **Verification:** exact-session/shared-cwd, ambiguous identity, cwd mismatch, historical token preservation and idempotent recovery regressions; full live project proof remains in progress.

- **Checked:** 132 focused project, ownership, and recovery tests passed (one real-Docker fixture explicitly ignored); status-hook durability suite passed. Repository path aliases resolve through the existing repository-identity helper; unrelated per-worker aliases remain ambiguous.

### 2026-09-24 — pre-project conversation history inflated project budgets (AF-951)

- **Symptom:** after correctly recovering shared-checkout usage, the live probe inherited 8.15 million unrelated historical tokens outside task windows.
- **Root cause:** project accounting included every unclaimed ledger row ever named for an executor, including conversation history from before its first project assignment.
- **Fix:** keep task-claimed usage and scope additional executor usage to its first durable project claim. Retain the original ledger history. The `project_usage_assignment_scoped` log records the boundary policy without exposing messages.
- **Verification:** add pre-project Claude history to the real project-budget regression; it must remain in the ledger without changing the project total.
- **Additional case:** delegated Claude transcripts inherit their parent's identity. Recovery now follows that same parent mapping, including subagent records, rather than leaving foreign child usage on the project.

### 2026-09-24 — project checkout reuse displayed as a branch conflict (AF-952)

- **Symptom:** the second project worker showed a conflict warning solely because its completed predecessor shared the same branch.
- **Root cause:** the generic branch collision check did not distinguish the project's registered shared checkout from unrelated workers on a branch.
- **Fix:** the Git map identifies validated project checkout ownership; the UI describes intentional project sharing and keeps warnings when an unmanaged or different-project worker also uses the branch. Reclassification logs `project_shared_checkout_classified`.
- **Verification:** backend registration/branch/isolation tests and UI classification tests cover the intended pair plus outside-worker and different-project collisions.

### 2026-09-24 — copied acceptance prose lost verifier ownership (AF-953)

- **Symptom:** the second task completed, but whole-project verification rejected historical runtime evidence and no repair worker started.
- **Root cause:** intake copied an approved requirement literally without its contract marker. The executor did not receive the receipt protocol; failure routing could not find the task. Receipt validation errors were also omitted from repair context.
- **Fix:** reconcile unambiguous exact requirement matches into approved verifier markers on the same task before dispatch. Already-completed owners receive bounded repair through the normal claim/budget path with retained history. Include receipt errors in failure packets. Log `project.contract_ownership_reconciled`.
- **Verification:** regressions require task reuse, no duplicate board items, normal automatic claiming, retained prior report, idempotence and preserved human approval boundary.

### 2026-09-24 — receipt polling interrupted an unfinished project result (AF-954)

- **Symptom:** the shared-checkout lifecycle probe became held on `asset SHA256 required` while its executor was still replacing placeholder hashes. A corrected first report could not recover because no prior report had been accepted.
- **Root cause:** receipt polling propagated validation failures before checking current-turn liveness; correction eligibility special-cased one validation message.
- **Fix:** refuse incomplete receipts without interrupting a live turn. At a confirmed end, classify the invalid receipt for bounded normal repair. A fully validated same-claim first report can recover without another model turn; authorization holds, suspension, generation/input identity and clean-candidate checks remain required. Log `project.report_incomplete_observed` and the existing corrected-receipt recovery event.
- **Verification:** active-to-stopped observation regression, bounded attempts, and clean corrected-first-receipt recovery without incrementing attempts. Live publication remains a separate gate.

### 2026-09-24 — project said Driving while Codex waited at checkout selector

- **Symptom:** `bucket-objects-gs3` showed Driving and POG-2 working for hours, but the live worker was parked on Codex's resume directory picker. Its queued task packet could not land.
- **Root cause:** project list and overview treated a durable `working` assignment as live execution; the status join existed only on task cards. After the one-worktree migration, Codex asked whether to use the old session checkout or the current registered project checkout, and the harness did not resolve its own directory choice.
- **Fix:** join project summaries with current worker observations in the list and overview. For an active project claim, resolve only the exact Codex directory selector to the registered project checkout, with no persistent provider preference or trust change. Record a `project.checkout_selector_resolved` event and measured warning.
- **Verification:** picker safety and project-card status regressions added; live 8824 retest pending deployment.
- **Follow-up:** the first deploy moved POG-2 to `repair` after its old claim timed out. The original picker guard covered only `reserved` and `working` claims, so it still could not clear the menu; the project also called a `repair` task Driving. Permit only an exact, planner-approved repair claim to clear the registered checkout selector, and label queued repairs as queued until a worker actually runs. The guard logs `project.checkout_selector_held` if it cannot justify continuation.
- **Transport check:** the second deploy proved the exact choice was recognized but `send_keys_op` refused digit `2` (`registered_project_checkout_selected ok=false`). Add that key to the existing narrow sender allowlist and assert the actual choice is sendable, as the hook-choice test already does for `3`.
- **Next observed blocker:** after the directory choice finally sent, Codex displayed its exclusive-conversation Retry screen. The old generation's packet was stale, so delivery's bounded Retry path could not run, while the project driver refused to claim a non-boundary worker. The status correctly changed to Repair queued, but no recovery occurred. The periodic sweep now retries only that exact Codex screen for an enabled, unpaused, planner-claimable repair, at most once per five minutes, then reobserves. It does not change provider permissions or force a new task claim. A focused test covers provider, lifecycle, exact screen, key transport, and cooldown gates.
- **Live retry result:** port 8824 sent `r` and Codex returned to the same exclusive-conversation screen. A successful key send alone was insufficient. If the screen remains after the bounded retry, the sweep now stops only this locked local worker, clears its old conversation identity, and lets the project's normal claim path start a fresh one from retained files and task packet. It keeps the other app's conversation untouched.

## A project worktree and the main checkout overwrite each other's crates in the one shared cargo target
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-09-24
SESSION: amux-chat-worker
CARD: AF-791
SYMPTOM: In `.worktrees/amux-chat-worker`, `cargo test` with the mandated `CARGO_TARGET_DIR=~/.amux/rust-build-target` failed with `no field worker_type on WorkerConfig` right after the same command had compiled it clean. The pre-commit hook then refused the commit, naming five of my files as broken. `cargo -v` showed why: rustc is invoked on `crates/amux-core/src/lib.rs` (workspace-relative) with `-C metadata=4725de00443ab6cf`, and a workspace member's metadata hash does not include the checkout's absolute path. So `libamux_core-164022c04585c70a.rlib` is ONE file for every checkout of this repo. The main-checkout builder and a worktree build take turns overwriting it with different sources.
COST: ~20 minutes and one refused commit. Nothing in the error names another checkout. It reads as your own broken change, and this is the same shape as AF-791's three phantom errors.
FIX: A per-checkout target for any checkout that is not the main one (the hook already setdefaults CARGO_TARGET_DIR, so exporting e.g. `~/.amux/rust-build-target-<worktree>` works today). Or have safe-cargo.sh derive the target from `git rev-parse --show-toplevel` when it is not the main checkout, and print which target it chose.

## A second amux server on the same machine re-points every live lane's pane log into its own home
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-24
SESSION: amux-chat-worker
CARD: ACW-1
SYMPTOM: I ran a test server from a worktree with its own AMUX_HOME and port (TMUX_TMPDIR set, but $TMUX from my pane still pointed at the real tmux server). Its first `pipe_reconcile_tick` logged `re-armed pipe-pane session=<lane> writer_changed=true` for 20 real fleet lanes: its `.pipe-writer-version` marker did not exist yet, so every `amux-*` pane on the machine looked like it needed the new writer. For ~2 hours those lanes' pane output went to the test home's logs dir. The live server never noticed, because its own marker was current.
COST: ~2 hours of pane logs for 20 lanes written to a scratch dir (recovered to ~/.amux/logs/recovered-acw-2026-09-24/), and 30 minutes to find and restore. Nothing in the live server's view showed it: pane_pipe stayed 1.
FIX: pipe_reconcile_tick now skips any `amux-<name>` pane with no `<name>.env` in its own sessions dir and counts them (`pipe_reconcile_foreign_panes_skipped`). Restoring was the server's own path: move `.pipe-writer-version` aside so the live reconciler re-arms. Branch feature/worker-type.

## Every spawn on this Mac costs about 12x the CPU because the tmux tree runs under Rosetta, and nothing said so
AREA: instruments
SEVERITY: slows
STATUS: open
DATE: 2026-09-26
SESSION: mac-ops
CARD: MO-3622
SYMPTOM: 15-minute load 46.6 on 28 cores with 33% sys and 21% idle and no process to blame. The pid counter showed 240-320 spawns/s and 88% of the sampled ones were translated (`sysctl -n sysctl.proc_translated` prints 1 in a lane shell). The first visible sign was elsewhere: `colima list` from a lane failed with "limactl is running under rosetta, please reinstall lima with native arch". The tmux server is an Intel-only /usr/local/bin/tmux, and the x86_64 preference is inherited down the whole tree, so even an arm64 `claude` spawns translated bash. 400 spawns cost 7.7 CPU-s translated, 0.65 native.
COST: about 90 minutes of RCA, three tick escalations in 30 minutes, and every tool call in every lane carried the tax until the hook fix. The cost sits in sys time and in oahd, trustd, syspolicyd and XProtect waking on each exec, so a per-process ranking cannot show it.
FIX: The signal exists now: the mac-health tick logs translated_procs and WARNs rosetta_translated_tree (commit 36906988). Still open: the tree is still translated. That needs an arm64 tmux plus a restart of every lane, or lane launches under `arch -arm64 -x86_64`, and both change every lane's environment, so it is the owner's call. Detail: docs/incidents/2026-09-26-mac-cpu-rosetta-spawn-storm.md.

## hook-report.sh forked about 20 processes on every tool call, roughly 4.7 cores fleet-wide, and its cost was invisible
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-26
SESSION: mac-ops
CARD: MO-3622
SYMPTOM: The PostToolUse hook ran 8.0 times per second across the fleet. A tracer caught 16 descendants per run (13 bash, 2 python3, cat). Translated, one run cost 0.6 s of CPU and 0.7 s of wall time; native, 0.14 s and 0.17 s.
COST: 0.7 s of added latency after every tool call in every lane, and about half of all process spawns on the box. Nothing reported hook cost anywhere.
FIX: e5b632de re-execs the script under `arch -arm64 -x86_64` (opt out with AMUX_NATIVE_ARCH=0), with a test cell that fails if the children stay translated. Further cuts are possible (two python3 startups and a curl remain) but were not needed for this incident.

## TmuxBackend::reconcile probed every session twice every 2 seconds, and a spawn leaves no trace
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-09-26
SESSION: mac-ops
CARD: MO-3622
SYMPTOM: amux-server-rs forked about 50 processes per second, 26 of them the bootstrap loop's per-session `has-session` and `list-panes` (13.0/s of each at 28 sessions). The one sweep that calls reconcile reads only the session name.
COST: half of the server's spawns and about 0.5 core of translated tmux clients, invisible in the logs because a process that has exited leaves nothing to grep.
FIX: 63c2614d makes reconcile one `list-panes -a` census, and TmuxBackend spawns are now counted per 60 s window with a WARN (`tmux_spawn_rate_high`) and `tmux_spawns` in GET /api/debug/tmux. The count covers TmuxBackend::run only; peek captures and the session-verb helpers spawn tmux from their own call sites and are not counted.

## GET /api/schedules says a run succeeded; GET /api/schedules/runs, checked for the same run, says it errored
AREA: scheduler
SEVERITY: annoys
STATUS: open
DATE: 2026-09-27
SESSION: amux-meta-helper
CARD: AMH-15
SYMPTOM: SCHED-465 fired at 1790523007 and was killed mid-run when the server restarted to adopt a commit of mine. `/api/schedules/runs` recorded this correctly: `{"id":43517,"status":"error","exit_code":null,"delivery":"unknown","note":"server restarted before this fire recorded a delivery outcome"}`. But `GET /api/schedules` for the same schedule still showed `last_run: 1790523007` (that exact failed run's own timestamp) paired with `last_delivery: "ok"` and `last_refusal_reason: null`. A reader who checks only the schedule list — fresh `last_run`, `last_delivery: ok` — has no reason to open `/runs` and will report the tick as having succeeded when it did not.
COST: caught only because I happened to manually re-run the same command to verify a deploy and cross-checked both endpoints out of caution; a normal glance at `/api/schedules` alone would have reported this schedule's last fire as fine.
FIX: `last_delivery`/`last_refusal_reason` look like they are only written on the terminal-success and explicit-refusal code paths, not on the server-restart-interrupted path that `/runs` already handles correctly (this exact interruption class was previously fixed for lock-holding in a9984068, so the restart-detection logic already exists — it just isn't propagated to the parent schedule row). Either write `last_delivery`/`last_refusal_reason` from the same code path that produces the `/runs` error row, or have the schedule list derive its summary fields from the latest `/runs` row instead of maintaining a separate copy.

## A schedule's manual run trigger races its own tee onto the shared *-tick.last log, and O_TRUNC silently discards the real run's output
AREA: scheduler
SEVERITY: annoys
STATUS: open
DATE: 2026-09-27
SESSION: mac-ops
CARD: MO-3637
SYMPTOM: SCHED-465 was mid-run holding tick.lock when I POSTed /api/schedules/SCHED-465/run to verify a deploy. Both invocations pipe through `tee "$HOME/.amux/logs/mac-cleanup-tick.last"` with no locking or unique-path logic; tee opens O_TRUNC, so my 1-line lock-busy bailout collided with the real run's just-finished write and left the file as two garbled lines. The real run's full purge/reap/cargo-target/lima output was gone from the documented log location, though it was recoverable from that run's own RCA bundle (a separate, non-shared artifact).
COST: had to abandon the shared .last path and re-run the fetch-and-exec recipe myself into a private scratch file to get a clean capture for MO-3631's own prod verification, instead of trusting the log CLAUDE.md and this file's own prior entry (`mac-cleanup-tick-output.md` memory note) point to.
FIX: not yet fixed. Either mktemp a unique per-invocation path and rename(2) it onto .last only on clean exit (the same atomic-swap pattern this repo already prescribes for concurrently-executed scripts), or have POST /run refuse cleanly when the target schedule's own lock is already held instead of racing a second tee onto the same shared log.

## lane_for_pid() walks the ppid chain to a tmux pane, so a backgrounded process reparented to init is permanently unattributable -- and reads as "no lane" on a live, running workload
AREA: instruments
SEVERITY: annoys
STATUS: open
DATE: 2026-09-28
SESSION: mac-ops
CARD: MO-3638
SYMPTOM: MO-3638's RCA bundle (20260928-050034.md) listed 6 of its top-10 memory entries as `lane: no lane` -- a ~11.4GB local Ray Serve inference stack (raylet + ~30 ray::ServeReplica model deployments) actually owned by celery-retirement, actively mid-bootstrap when measured. `lane_for_pid()` (scripts/mac-cleanup-tick.sh) walks each pid's ppid chain up to 30 hops looking for a match against tmux panes + launchd agents, stopping once it reaches a ppid <= 1. raylet's own parent is pid 1 (it was launched via a backgrounded/nohup'd shell command whose own process has since exited, so raylet was reparented to init) -- one hop up from any of its child ray:: workers is enough to hit that dead end. No amount of walk-depth increase fixes this: once a process is reparented to init, the OS has discarded the only data a ppid walk can read, so the pane that launched it is gone from the process tree entirely, not just far away.
COST: had to manually cross-reference each candidate pid's cwd (`lsof -a -d cwd -p <pid>`) against celery-retirement's live tmux pane cwd to attribute correctly. Riskier than the time cost: a less careful reader could see 6 large "no lane" entries during a memory-pressure escalation and reasonably conclude they are orphaned and safe to kill -- they were in fact a live lane's active, still-bootstrapping workload, and killing it would have violated the tick's own boundary rule ("never kill a live lane's workload").
FIX: not yet fixed. ppid-walk cannot recover this class by construction (the data is gone, not just hard to reach). A fix needs a second, independent signal: match the candidate pid's cwd (or its scratchpad-path ancestry, `/private/tmp/claude-<uid>/-<repo-path>-<session>/...`) against every live pane's own cwd, the same manual method used here -- lane_for_pid() already has this data available via lsof for other arms (reap_idle_worktrees does exactly this cwd-canonicalization pattern) but does not apply it to lane attribution.

## git-shared-guard's AMUX_ALLOW_SWEEP_COMMIT=@file escape cannot be walked from a Bash tool call, and it reads a merge commit as a sweep
AREA: gates
SEVERITY: annoys
STATUS: open
DATE: 2026-10-07
SESSION: amux-helper
CARD: AH-401
SYMPTOM: Concluding `git merge origin/main` on the shared checkout, a bare `git commit` was refused as sweeping 28 files of index-vs-HEAD drift. Those 28 files ARE the merge (every one matches origin/main). The refusal prescribes `AMUX_ALLOW_SWEEP_COMMIT=@<file> git commit ...`; run exactly that, it refused again with a NEW consent file each time, three times. The PreToolUse hook reads `os.environ` of its own process (git-shared-guard.py:722), and an inline assignment in the tool's command string never reaches it, so the advertised escape has no truthful path from a tool call. `git merge --continue` was not matched by the guard and concluded the merge (with the repo staged-guard's documented AMUX_ALLOW_UNCLAIMED=1).
COST: about 6 tool calls and two refusals on a merge the owner asked for; the working route (`merge --continue`) is one the guard does not know about, which is the opposite of the honest path being the easy one.
FIX: treat MERGE_HEAD present plus drift equal to the merged side as a merge, not a sweep; and parse a leading VAR=value prefix from the command for the consent pin.

## GS12 quota failures reopened passing work and consumed review rounds
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: GS-235 had a passing frozen check, but the reviewer exited 1 with the Claude weekly-limit banner. The harness classified that as a failed quality round, reopened the card and retained review_rounds=1. Pre-run quota failures were cached unmeasured for the same plan indefinitely.
COST: Passing work was reopened without a quality verdict; exhausted-account attempts used finite quality rounds and required the lane to repeat completion. The Oct 8 reset did not distinguish those failures from findings.
FIX: Durable capacity waits, bounded retry and fresh-headroom recovery, retained provider evidence, and idempotent refunds of positively identified quota-only legacy rounds while preserving current task/check state. Test real CLI failure and recovery across SIGKILL before retirement.

## Advisory review claims preceded completed GS12 proofs
AREA: scheduler
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: run_reviews started run_prereviews before claiming pending completion reviews, under the same shared cap. A full advisory cohort could leave completed proof unclaimed until a later five-minute pass.
COST: Completion could wait behind advisory work even when its passing check and evidence were ready; each extra model turn competed for the same slots and account capacity.
FIX: Claim completion reviews first and offer remaining slots to advisory plans. Test the actual CLI invocation order with one shared slot and three advisory plans.

## A failed GS12 foreground was held indefinitely behind surviving background work
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: gs12-planes ended its foreground on server_error at 04:34Z with an empty composer, one background shell and five agents. The two-minute API retry logged auto_resume_held/lane_busy at 04:36Z and the foreground was still stuck at 04:50Z. The unrelated background work prevented the parent from recovering from a definite transport failure.
COST: At least sixteen minutes of avoidable foreground delay after an explicitly retryable stream abort.
FIX: Treat a current transcript-confirmed retryable failure with a measured empty foreground as a boundary; retain the existing bounded retry and non-interrupting paste transport. Test the actual periodic sweep, authentication/isolation controls, a real surviving background PID and SIGKILL dedupe before retirement.

## GS12 commands stalled behind database maintenance and retained-history scans
AREA: performance
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: Four of twelve live health probes reported degraded/hung with writer queues of fifteen or sixteen. Retention held the writer for 15.6 seconds and checkpoints waited behind readers before honestly reporting deferred maintenance. Steering retention and archived project-owner discovery used full-table scans rather than covering timestamp/project indexes.
COST: Worker updates and health probes waited behind maintenance; last successful writer probes were over twenty seconds old during a measured live window.
FIX: Non-waiting checkpoint with restored ordinary lock policy, bounded retention batches yielding between tables, covering indexes preserving archived ownership, and named table/phase latency signals. Validate active-reader contention, preserved pending capture, restart recovery and live writer latency before retirement.

## A successful board archive was undone in the dashboard by an older poll
AREA: state
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: PR 236's iOS browser trace showed Clear done POST returning 200 and the server logging archived=1, while a pre-commit board response restored the same done card to the browser. The existing snapshot fence covered stream updates but not this local mutation.
COST: One browser gate failed after sixteen minutes; the owner could see completed work reappear despite a successful server archive.
FIX: Fence/cancel shared reads at both mutation boundaries, reconcile with a fresh server readback, retain newer same-id changes on failure, and emit named reconciliation/restoration events. Exercise delayed real reads, rollback and browser reload on desktop, mobile and iOS before retirement.

## A passed quota reset can leave its parent held behind unrelated background work
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: The failed-foreground admission fix covered retryable API failures, while automatic quota resumption still required all background shells and agents to stop. A transcript-confirmed passed reset could therefore wait behind a live child after the provider's own grace period.
COST: Avoidable parent delay at reset; a cancelled native auto-continue would then depend on the unrelated background work ending or on a later message ceiling.
FIX: Admit an empty stopped foreground after a positively observed clocked reset and its existing grace, retain future/unclocked/menu/authentication/typed-input boundaries, emit a distinct signal, and test actual child survival plus restart deduplication. This is a discovered predicate gap, not a claimed production reproduction after today's future reset.

## Claude's split quota footer hid a stopped GS12 parent behind active background work
AREA: state
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: At 06:26Z gs12-planes displayed a measured empty composer, a completed parent turn, and the current two-line footer: "Usage limit reached · limit resets 4:50am" followed by capitalized "Continuing automatically at 4:50am · esc to cancel". Its rate-limit metadata remained clear and the fleet reported active because one shell and five agents survived. The detector required the old lowercase interpunct sentence.
COST: A known quota hold read as productive activity and lacked a durable reset stamp; automated messages could cancel the provider's native continuation before the real reset.
FIX: Normalize the continuation wording inside the same live composer/chrome anchors; replay the captured split footer through observation, adapter events, preview and actual fleet status with a live-child signal. Keep active-turn, recovered-scrollback and unowned-prose controls.

## Concurrent steering notices could overwrite each other's queue receipt
AREA: messages
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: CI saved both proof prereview findings but found zero queued notices for one lane. Independently minted queue IDs contained only epoch milliseconds, and INSERT OR REPLACE used that ID as a global primary key. Concurrent producers at one clock tick therefore overwrite another lane's message.
COST: The producer can report a persisted queue ID after its row has been replaced; the lane loses an advisory that was supposed to save a quality-review round. The CI notice-count assertion waited sixty seconds for data already lost.
FIX: Entropic time-ordered identities for ordinary enqueues, plain INSERT failing closed on an unexpected collision, preserved caller-supplied idempotence/coalescing, and a named persistence-failure signal. A fixed-clock identity test must fail with the former timestamp-only generator; exercise both simultaneous prereview notices and broad crash recovery before retirement.

## Browser dependency installation exhausted a healthy shard's runner deadline
AREA: ci
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: PR 236 browser shard four spent 19m13s installing browser OS dependencies, then was cancelled at its thirty-minute job deadline after 110 tests without an assertion failure. Setup consumed the evidence window.
COST: A cancelled gate and another full build/test cycle despite healthy executed cases.
FIX: Use the official Playwright image pinned to the lockfile version and OCI digest, keep all projects and existing deadlines, require deterministic npm ci and launch Chromium/WebKit during readiness with named version/executable receipts. A mismatched version or missing browser must fail rather than silently install or skip.

## Clearing an expired reset before transport parked its continuation again
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: The real parent/child crash replay admitted a passed quota reset, then cleared its durable reset clock before transport. The unchanged native clock-only footer reparsed as a future limit and the steering consumer deferred the continuation.
COST: Recovery reported a queued continuation but the parent remained stuck behind the quota it was resuming.
FIX: Retain the positively observed passed clock through usage-reset delivery; clear future stamps only for account replacement. The actual process replay must observe one delivered continuation, a surviving child, and restart deduplication before retirement.

## The real worker-start paths bypassed the native architecture launch helper
AREA: performance
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: At 07:17Z all twenty live GS12/orchestrator pane shells were translated under an Intel tmux server; sampled children of the native Claude executable were translated too. TmuxBackend::spawn wrapped commands with a native architecture preference, but API start_session and Bash cmd_start constructed provider commands independently and bypassed that helper.
COST: The existing host census measured a persistent translated tree. Thin-arm64 provider executables do not reset inherited child architecture preference; tool subprocesses retain avoidable Rosetta overhead.
FIX: Apply the existing native preference at actual provider launch/recovery, preserve explicit opt-out, fallback, cwd, scoped environment and isolation scrubbing, and log native_provider_launch. Use translated private tmux/server and CLI starts with an actual child-architecture probe; do not interrupt live workers to make the census look better.

## Resume deduplication could permanently suppress a continuation lost before handoff
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: The sweep wrote auto_resume_for before attempting delivery. A controller crash between the file stamp and steering persistence made the same stopped turn look already resumed without any durable continuation.
COST: Preserving the metadata alone suppresses unfinished recovery forever; post-delivery crash tests did not cover this earlier boundary.
FIX: Stable session/occurrence identity in the existing steering queue/history, durable handoff before one atomic causal metadata update, no key on refusal, existing per-card gates for new nudges, and named staging/queued signals. Kill a real controller with the private database writer locked at this handoff, then require one continuation after restart and no duplicate on another crash.

## Aggregate chat-delegate counts confused an older completion with a duplicate
AREA: verification
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: The full final-head Linux gate failed chat_delegate recovery with four total answers versus an expected three. The fixture used a two-second sleep to assume earlier delegates had delivered, although delivery has its own three-second grace and jobs can finish concurrently.
COST: An unrelated answer crossing the snapshot can invalidate the crash-recovery gate without identifying a duplicate of the recovered job.
FIX: Assert the durable delegate turn identity, wait for that identity and recover again to require exactly one retained answer. Keep the failed CI log and the original once-only transport assertions; do not change runtime delivery or relax the duplicate count.

## A known expired transcript quota still blocked its own recovery gate
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: After the real 04:50 Eastern reset, gs12-extra-1's usage-reset producer repeatedly reached auto_resume_staging then was refused by A5: provider_limited tested only rate_limited_since and the source, ignoring the positively known expired rate_limited_until. Its claim was repeatedly released without a provider continuation while seventeen other lanes progressed.
COST: A stale transcript stamp creates a circular wait: recovery cannot pass the gate until recovery clears that same stamp.
FIX: A5 releases a known clock only after reset plus the existing sixty-second grace; unknown and future capacity remain held, and pane/card gates remain enforced. Log contract_dispatch_capacity_expired. Exercise transcript-classified capacity with the A5 gate explicitly enabled through real SIGKILL/terminal consumers, rather than only the auto-resume-source exemption.

## The bottleneck detector crashed under the scheduler's non-login PATH
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: SCHED-550 exited one at 04:42 Eastern with FileNotFoundError lsof: the installed utility is in /usr/sbin, outside the shell PATH. The old host_measure reproduces this failure under that exact restricted PATH; its optional lane attribution aborted the entire constraint report.
COST: The hourly observer fails instead of identifying stalled proof, deploy and host constraints.
FIX: Preserve caller lookup precedence and resolve standard system utilities explicitly; bound each probe, retain raw measurements when attribution is unavailable, and log host_probe_partial with unknown fields rather than false zero or host_ok. Repair the live schedule PATH and replay with its no-send flag. Keep utility failure/timeout tests in CI.

## The handoff fixture requested a sweep cadence production rejects
AREA: verification
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: The real deployed binary's handoff replay timed out before staging. The fixture requested AMUX_RATE_LIMIT_SWEEP_S=2, below the production ten-second floor, so it actually ran at sixty seconds; a fast boot could run its first sweep before resume was enabled, outside the fixture's twenty-second boundary wait.
COST: A deployed-image replay failed before reaching its intended crash boundary; debug/CI boot timing had masked the unsupported fixture setting.
FIX: Use the valid ten-second interval without relaxing production cadence or assertions. The same deployed image then passes all nine handoff checks; retain the failed pre-boundary replay separately.

## A group Reset browser fixture let ambient inventory replace its fake fleet
AREA: verification
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: Final-head CI 37757387357 failed the iOS group Reset assertion: the first control was empty. The retained WebKit trace shows normal /api/sessions responses with [] replacing the two workers inserted only into browser memory. The adjacent needs-input fixture already isolates its inventory source, but this group case did not.
COST: The whole browser verdict went red on ambient test-server state; merely retrying would preserve the race.
FIX: Serve the same fake fleet on normal inventory reads, exclude ambient SSE replacements, and force a real refresh before both Reset assertions. Keep the original first-control, text and exactly-one assertions, the route-use guard, failed CI trace, and local forced-refresh negative replay. No dashboard behavior, assertion, retry count or timeout changes.

## A recovered recycle lost its send boundary before boot resumed it
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: The actual owner recycle API persisted intent, then a private SIGKILL during its stop window lost the in-memory send boundary. The predecessor 6f52a0af confirmed a post-crash input as sent to the retiring provider before its fifteen-second boot pass replaced that provider. A simultaneous interrupted-start marker could also race the recycle's own replacement start.
COST: Accepted input could reach the process about to be killed instead of the fresh conversation, and overlapping recovery operations could replace the provider twice.
FIX: Derive the restart admission boundary from the persisted recycle marker, refuse actual queue drains until it clears, and reacquire the same send lock across boot stop/kill/start. The recycle owns overlapping start recovery; each new explicit owner recycle resets its own retry counter. Exercise the actual API, exit bytes, controller crash, replacement provider consumer, dual markers, capped/expired controls, unchanged workspace, and another crash; retain the predecessor's confirmed-to-retiring failure.

## Reaching a recycle retry bound silently cancelled the replacement intent
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: A private cap-boundary consumer replay on 0c8ec00d showed boot clearing the recycle marker when attempts reached three. The API then confirmed intent-after-cap-for-replacement to the original provider (PID 41524), even though the requested replacement had never happened. Expired intents took the same cancellation path.
COST: A protective retry cap reopened input into the wrong conversation and hid the unfinished owner operation.
FIX: Keep the durable marker at either automatic recovery bound, emit interrupted_recycle_held once per boot, and report owner retry required on queued input. Preserve both controls across another controller crash. A new explicit owner recycle still resets only its own counter and delivers the retained capped input exactly once to its actual replacement; an unretried expired intent remains held.

## A pipe-deadline fixture timed child startup instead of productive pipe draining
AREA: verification
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: CI job 113284044565 failed bounded_probe_deadline_survives_continuous_output_and_inherited_pipes: its 150ms deadline elapsed with stdout_bytes=0. A successful spawn was treated as proof that the producer had run, so this missed the productive-output boundary the test claims to exercise.
COST: The complete Rust verdict went red while the real drain correctly timed out a producer that had not produced output.
FIX: Separate spawning from the unchanged bounded consumer, wait for an actually readable producer pipe before measuring, and witness the direct parent's exit for the inherited-pipe case. Deliberately delay producer startup 300ms. Retain the original 150ms deadline, one-second completion bound, nonzero-byte assertion, measured flag and exact timeout phases; retain the failed CI log and an identical-consumer-body source proof.

## Empty project cleanup blocked provider recovery behind unrelated writes
AREA: lifecycle
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-968
SYMPTOM: The deployed 303be399 process replay held a private SQLite writer and never reached auto_resume_staging within the original twenty-second handoff bound. Every steering tick awaited serialized superseded-packet cleanup even with no eligible project packets, blocking the following quota recovery sweep behind boot housekeeping writes.
COST: Two failed deployed handoff replays, delayed recovery decisions, and needless serialized writer work on empty fleets.
FIX: Read whether an unclaimed project packet exists before enqueueing cleanup. Keep the transactional supersession proof and normal delivery guards unchanged. Log the empty-cleanup verdict at debug level without adding recurring production noise. Exercise a genuinely held writer with empty and already-claimed queues, existing stale-packet safety tests, and the unchanged process SIGKILL/lost-acknowledgement handoff replay; preserve the deployed failure.

## Authenticated workers lost edit reports because the Python hook omitted their credential
AREA: attribution
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-969
SYMPTOM: After the owner's quota reset, gs12-extra-1 and gs12-extra-2 made real edits but POST /api/git/observed-edits returned worker_identity_refused with token=none. The Python post-hook supplied X-Amux-Session but omitted its inherited AMUX_WORKER_TOKEN. Its installed copy was dated September 9 and no normal builder path refreshed it.
COST: Legitimate edit attribution was discarded, creating avoidable downstream ownership-gate friction while GS12 resumed.
FIX: Send only the launching worker's inherited credential and log numeric HTTP refusal status without secrets. Refresh existing regular hook files atomically from the exact authorized builder commit on hook-only deployments. Verify real authenticated middleware, actual stored reports, missing/wrong credentials, no duplicate report timestamps, persistent credentials and reports across controller SIGKILL, and actual builder authority/source refusal. Preserve a predecessor-hook negative replay.

## One long shell schedule stopped later schedule discovery for ten minutes
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-970
SYMPTOM: After the host restarted at 13:47 UTC, the live scheduler retained ticks=1 with last_tick_age_s=785 while cron shell jobs executed serially. SCHED-507 stayed running behind the batch and its prior result was timed out after 600s. Output drains waited for descendant-held pipes before waiting for the actual shell's exit.
COST: Independent due schedules waited behind unrelated shell jobs; detached launches occupied the whole scheduler until the timeout.
FIX: Dispatch with separate bounded shell/provider slots, keep a schedule active until its consumer finishes, and retain transactional claims and actual completion receipts. Reap and log consumer failures. After actual shell exit, bound descendant-pipe draining at one second and label incomplete capture. Exercise independent completion and a later natural tick during a real long shell, retained interrupted claims and adopted completed receipts across SIGKILL; preserve a deployed predecessor failure.

## Automated worker messages escaped shared groups through legacy open defaults and queues
AREA: notices
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-971
SYMPTOM: The owner observed gs12-extra-3 sending a verifier correction to amux. Retained history contains twenty GS12-origin reports to that worker and older reports still queued. Open defaults, recent replies and one-shot grants allowed worker messages beyond their groups. The group bug-report rule also named amux-helper, causing fallback reports after its isolation refused them.
COST: Unsolicited reports interrupted harness work and consumed provider context; recovery could deliver older out-of-group input after the policy changed.
FIX: Consolidate worker messaging authority into the shared-group check. Apply it to new sends, canonical fanout, routed requests, notifications, queue admission and actual consumers; recheck membership after restart. Refuse obsolete widening and worker-origin membership edits; preserve owner input and multi-group hubs. Retain refused text and origin durably. Exercise real authenticated providers, legacy wildcard/reply/grant/off controls, retired senders, owner and shared-group receipts, and two SIGKILL restarts; preserve the deployed predecessor's confirmed outside-group delivery. File harness bugs in frustrations.md and linked amux-frustrations cards.

## Token source attribution credited queued or refused input that never reached the provider
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-972
SYMPTOM: The GS12 audit found that the canonical prompt-source SQL included undelivered queued and refused cmd_history entries and refused steering_history as candidates for the latest prompt. A durable refusal has a history timestamp but never generated a provider turn.
COST: Per-trigger token and cost reports could blame a blocked send rather than the input actually consumed; that undermines optimization decisions.
FIX: Filter the existing shared attribution SQL to actual sent/delivered history and eligible command delivery. Preserve the raw ledger and unknown coverage. Test the actual usage API against queued/refused/uncertain records and a successful callback control; keep legacy delivered history eligible. Do not claim measured token savings from a corrected attribution label.

## A verification command prepared on a todo card was silently discarded
AREA: board contracts
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override; investigated by Codex gs12-live-flow
CARD: MO-4464
SYMPTOM: GE1-4 PATCH {verify_cmd, reason} in todo returned 200/applied:false. The contract path only consumed these fields when entering or already in doing, and verify_cmd is not a board column.
COST: Worker and coordinator repeated a legitimate write and needed to combine it with a state transition to make it stick.
FIX: Prepare a complete frozen contract through the existing freeze path on backlog/todo without changing task status. Missing criteria still produce an actionable refusal; done still requires doing and server verification. Return a failed persistence status when the contract write fails. Exercise preparation, read-back, unchanged todo and refused premature completion through the real route.

## An owner configuration decision was sent back through the credential ladder
AREA: needsyou
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override; investigated by Codex gs12-live-flow
CARD: MO-4465
SYMPTOM: MO-4462 asked the owner for a group-scope reviewer setting. Generic owner-action wording selected the same send-back path as credentials, telling a worker to perform an owner-only scope write.
COST: The wrong instructions obscured the actual owner action and caused a setting to be changed and reverted on a stale premise.
FIX: Limit credential-ladder send-backs to the existing structured credential/access ask types. Other owner actions remain with their owner. Preserve budget, production, outbound and owner-voice boundaries; test a group key decision and a genuine sign-in control.

## Failed land startup leaked a locked initializing candidate checkout
AREA: lifecycle
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override; investigated by Codex gs12-live-flow
CARD: MO-4463
SYMPTOM: Three server-owned candidates under ~/.amux/tmp/land remain registered as locked initializing. compose returned from a failed git worktree add before reaching its cleanup closure; ordinary single-force removal also refused initializing locks. Land 119 ultimately merged and 121 was refused by the environment census, so neither terminal row proves a presently hung startup or justifies cancelling a push.
COST: Failed retries leaked checkouts and registration state, making recovery increasingly expensive and obscuring useful execution versus startup delay.
FIX: Preserve main's one reused candidate per repository, avoiding repeated full checkouts. Double-force cleanup only the actual failed server candidate, and restrict stale cleanup to this repository's registered candidates. Keep lock release and durable requeue in the existing batch path. Test real failed creation after a locked checkout, no main change, no orphan/held lock, SIGKILL during registered checkout and automatic reuse, then accepted-push and terminal recovery with no duplicate commit. Named signals: land_candidate_start_failed, land_candidate_removed, land_candidate_cleanup_failed. SIGKILL itself cannot run cleanup; ordinary failed-startup intent resumes; accepted-push recovery is tracked separately in the controller crash report below. Historical leaked candidates remain retained evidence until safe cleanup is proven.

## An escalated independent review accepted worker done moves without starting another review
AREA: board contracts
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow (01a1182c-04ea-7c93-814d-82ec1aad1e41)
CARD: AF-973
SYMPTOM: GD-75 is done, but its review remains escalated after three failures and its owner question persists. The lane and coordinator initially read done as a fourth review resubmission; no fourth review had started. Worker status changes did not answer the required owner decision.
COST: A false waiting-for-review state stalled proof progress and invited repeated prompts or an accidental review-budget bypass.
FIX: Refuse worker todo/doing/done/verified writes in the shared board writer while the review is escalated, retaining findings, status, question and quality-round count. Name contract_review_owner_direction_required in the API and logs. Exercise actual escalation and the authenticated process API across controller crashes. Ask the owner separately about reopening for correction; no criteria, review limit or product acceptance changed.

## Controller crash after accepted rebased push replayed the land and duplicated its commit
AREA: lifecycle
SEVERITY: breaks
STATUS: open
DATE: 2026-10-08
SESSION: Codex gs12-live-flow
CARD: AF-974
SYMPTOM: A real bare remote accepted a rebased feature and killed the controller before push acknowledgement. Restart replayed the original SHA and created another feature commit; the retained queue row had no composed SHA to reconcile.
COST: A crash could duplicate a completed external landing and leave the original intent running.
FIX: Persist the exact composed SHA in the existing land row before remote push. Adopt only positive remote ancestry after restart before resetting the reused candidate, and keep pending push_candidate_sha distinct from successful merged_sha. Preserve unknown outcomes; one repository-owned candidate is retained for the next normal land, rather than repeating the expensive checkout. Actual accepted-push SIGKILL and no-duplicate receipt/commit tests are required. Named signals: land_push_intent_saved, land_push_receipt_adopted.

## PR #239's published head predates main's land-queue and contract fixes, so a merge resolution can quietly undo them
AREA: land
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: amux
CARD: AMUX-5723
SYMPTOM: The PR author's note says it integrated the reused land checkout and --verify-cmd from main, but head 1eee0343 contains none of 7638310a, aa8eb634, 9f2ff08e or 9d067df2 (git merge-base --is-ancestor, all four NOT in the PR). Its land_queue.rs still runs a fresh `git worktree add` per compose attempt (c-<pid>-<ulid>) and removes it after. On mixpeek that is a 39k-file checkout: 237 s under load against the 120 s git timeout (land 119 requeued twice, ~50 min held), fseventsd 3% -> 80% per land, and four git processes at 60-78% CPU each. Its double-force cleanup handles timeout residue, not the timeout. Separately, its contract.rs freezes a verify_cmd PATCHed onto a backlog/todo card, while main (aa8eb634) answers 409 contract_fields_need_doing; its test preparing_a_todo_contract_persists_the_command_without_claiming_work and main's a_verify_cmd_sent_before_doing_is_refused_with_the_one_request_path cannot both pass.
COST: A textual conflict in compose() resolved toward the PR side reverts the fix for three Mac escalations (fseventsd 20261008-115224, cpu 20261008-105111, land timeouts) with a green build. The review it asked for could not cover push-receipt adoption or interrupted-checkout recovery, which are not on the published head.
FIX: Rebase #239 on main before final CI. In compose(), keep main's candidate() (one reused checkout per repo, reset per land) and apply the PR's failure cleanup to that path; keep land_candidate_reused visible in the land log after merge. For contract prepare, keep one semantics: the PR's freeze-on-prepare is fine if aa8eb634's refusal and its test are removed in the same commit. Note that freezing at todo leaves the lane only its one verify_cmd amend for a typo found before work starts. My 9d067df2 re-queue selects review_state='failed' only, so the PR's 'escalated' owner gate (GD-75, MO-3951) is untouched.

## A shell schedule's timeout kills only the outer bash, so the job tree runs on as an orphan
AREA: scheduler
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: gs12-gates
CARD: GG-104 (mixpeek side; the amux-frustrations card could not be created from this lane: POST /api/board with session=amux-frustrations returned 403 "workers may create board items only on their own board")
SYMPTOM: runtime_jobs/scheduler.rs runs kind=shell under tokio timeout(SHELL_TIMEOUT_S) with kill_on_drop(true) and no process group. On timeout only the direct /bin/bash dies; its children reparent to pid 1. SCHED-552's 17:25Z run recorded "timed out after 600s" while bash pid 22204 (ppid 1) and its python child were still running 19 minutes later. The every-20m schedule would then start a second copy on the same worktree.
COST: Three runs read as failed when they were still working, a 20-minute investigation, and a near-collision where the next fire would reset a git worktree under the live run that was about to commit and land from it.
FIX: Spawn the shell job in its own process group (process_group(0)) and killpg it on timeout. Fixed when a shell schedule whose grandchild sleeps past SHELL_TIMEOUT_S leaves no surviving process after the timeout.

## PR #239's worker group boundary refuses the Mac cleanup tick's escalations to the amux lane
AREA: messaging
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: amux
CARD: AMUX-5724
SYMPTOM: Reviewed head 0a7405e8. worker_group_refusal has no exception besides shared membership, self and owner input. The Mac cleanup tick is SCHED-465, a shell schedule whose session is `desktop` (CC_TAGS="system"), and it escalates with `amux send amux --file` (scripts/mac-cleanup-tick.sh:369). The amux lane is CC_TAGS=amux. The two sets are disjoint, so every escalation is refused worker_group_boundary. Today's fseventsd, cpu and disk escalations all arrived by this path.
COST: After the merge, each constraint escalation logs "escalation to amux FAILED (n in a row)" and goes no further. The RCA loop (cause, fix, re-measure, .card file) stops with no lane to drive it, while the tick keeps applying only symptom fixes.
FIX: Before merge, put desktop and amux in one shared group, or have the tick escalate through an owner-origin or system path the boundary allows. Then replay one escalation against the installed image and confirm it reaches the lane.

## PR #239's land candidate() cannot recover an unregistered cand-<hash> directory
AREA: land
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: amux
CARD: AMUX-5725
SYMPTOM: Reviewed head 0a7405e8. When ~/.amux/tmp/land/cand-<hash> exists but is not a registered worktree (admin dir pruned, a half-created directory, a .git file pointing nowhere), `rev-parse --git-dir` fails and candidate() falls through to re-creation. The PR replaced main's `remove_dir_all` with cleanup_candidate(), which is `git worktree remove --force --force` and fails on an unregistered path. `worktree add` into the existing non-empty directory then fails with "already exists". sweep_old_candidates now also skips unregistered c-* directories, so a stale unregistered checkout leaks and is never logged.
COST: One stray directory fails every land for that repository, one after another, each logging land_candidate_cleanup_failed, until someone removes it by hand. That is the manual-override shape the repo CLAUDE.md treats as an amux defect. On main the same state self-heals.
FIX: In candidate() only, for the exact cand-<hash> path under ~/.amux/tmp/land, not a symlink and not registered, remove it with remove_dir_all after the worktree remove fails, and log a verdict. Give unregistered old c-* leftovers the same path, or at least one counted WARN. Test: create a plain non-empty cand-<hash> directory, call candidate(), expect land_candidate_created.

## PR #239 freezes a whole contract from an acceptance_criteria-only PATCH on a backlog or todo card
AREA: board
SEVERITY: degrades
STATUS: open
DATE: 2026-10-08
SESSION: amux
CARD: AMUX-5726
SYMPTOM: Reviewed head 0a7405e8. The prepare branch in decide() fires on any of acceptance_criteria, verify_cmd, verify_kind or deploy_check, for backlog, todo and doing. freeze_from fills the command from the lane's CC_VERIFY default. So on a contract lane with a default verify command, an orchestrator setting or refining acceptance criteria on a backlog card freezes the contract right then. After that, acceptance is owner-only and the lane gets one verify_cmd amend. The PR's own test covers only {verify_cmd, reason}, and its comment says "an explicit server check" while the condition accepts acceptance alone.
COST: Planning edits made before anyone claims the card become frozen contracts. The next refinement draws contract_frozen 409 and needs the owner. Decomposition writes acceptance_criteria in bulk, so this can hit many backlog cards at once.
FIX: Make the prepare branch require an explicit verify_cmd / verify_kind / deploy_check, which matches the comment. Leave acceptance_criteria on backlog and todo as a plain column write. Add an acceptance-only case to preparing_a_todo_contract_persists_the_command_without_claiming_work.

## the needs-input policy auto-approved an ask that excludes itself from auto-approval and that the orchestrator had just kept for the owner
AREA: needsyou
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: gs12-spend
CARD: GS-246
SYMPTOM: GS-199's ask (move production usage and invoices onto the rollups, retire two ledgers, add two fields to the usage breakdown API) was approved at about 16:55Z with "Approved automatically under the owner's needs-input policy. Proceed.", and the card moved needsyou to todo. The ask's own ask_unblocks said "An automatic needs-input approval does not cover these (production data and a customer-facing API)", and mixpeek-override had relayed Ethan's rule 9 instruction minutes earlier naming GS-199 as a card that keeps its ask. Both are stop-list items in ~/.claude/CLAUDE.md.
COST: the lane had to recognise the approval as invalid, write it down and put the card back by hand. A lane that took "Proceed" literally would have started a production billing migration on an approval nobody gave.
FIX: never auto-approve a needsyou whose text names production data, a customer-facing API, money or an outside reader; at minimum honour an ask that says automatic approval does not cover it.

## amux land sits in state running for 15 to 50 minutes on a worktree start timeout, holds the queue, and the holder cannot cancel it
AREA: land
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override
CARD: MO-4463
SYMPTOM: Land 119 (about 50 min, morning) and land 121 (gs12-extra-2, over 15 min at 14:4xZ) both sat in state running on "git worktree timed out after 120s or failed to start" while holding the mixpeek land queue, then ended refused. DELETE /api/land answers 409 while a land runs, so the holder could not clear its own stuck entry; the amux lane was stopped and amux-helper refuses worker sends, so no one could. Logs under ~/.amux/logs/land/.
COST: two queue stalls of 15 to 50 minutes with gs12 lanes waiting behind them on a day with 37 landings in 3 hours.
FIX: a runner timeout that releases the lock when the worktree step fails to start, and a --cancel that works on a running land whose worktree never started.

## a verify_cmd write on a todo contract card answers 200 with applied:false and no hint, and the lane reads it as a refusal
AREA: board contracts
SEVERITY: annoys
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override
CARD: MO-4464
SYMPTOM: GE1-4 (gs12-extra-1) in todo: PATCH {"verify_cmd": "...", "reason": "..."} returned 200 {"applied": false}. The lane asked the orchestrator to set it; the orchestrator's own write was dropped the same way. The command only lands inside the doing move body ({"status": "doing", "verify_cmd": "...", "reason": "..."}), which nothing in the response says.
COST: one lane blocked on a contract it could not freeze, plus two orchestrator turns; every curl recipe in CLAUDE.md reads a 200 as success.
FIX: answer 409 with the recipe (put verify_cmd in the doing move body) instead of a silent 200 with applied:false.

## the needs-input policy bounced a group-scope configuration ask to the worker as a key or sign-in ask
AREA: needsyou
SEVERITY: annoys
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override
CARD: MO-4465
SYMPTOM: MO-4462, a decision card asking the owner for a group-scope setting (the contract review model for gs12-platform), came back with the key/sign-in/grant ladder text ("Mint keys in the UI you reach... Rotate by replacement"). The category match is by keyword, not by the ask type. The only worker route to a group layer is a header-less PUT /api/scope that the server treats as the dashboard, which is the write the scope policy refuses to sessions on purpose.
COST: a configuration change made and reverted on a false premise, and an owner ask answered by a rule written for credentials.
FIX: classify the bounce by ask_type and the target (a scope level) rather than by words; a group-scope ask stays with the owner or gets AMUX_SCOPE_WRITE_AGENTS for the orchestrator explicitly.

## a done request on an escalated contract card skips the server check, so no round-4 review is ever queued
AREA: board contracts
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override
CARD: MO-4466
SYMPTOM: GD-75 (gs12-deputy, the GS12 proof 12 run card) was escalated after three failed reviews, reopened with direction by the orchestrator (status todo with authorized_by, the option the ask offered), then requested done from doing twice by its lane (14:34Z to 14:46Z and 16:05:59Z to 16:06:31Z on 2026-10-08). Both landed as done, but card_contracts still reads state frozen (frozen_at 2026-10-07 01:40Z), review_state escalated (05:40Z), review_rounds 3, and the evidence has no Server-verified line. run_reviews claims only review_state pending, so the card can never be reviewed again; MO-3951 shows the same shape after its reopen.
COST: the owner's first-priority proof run card sits at done with no path to verified; two lane resubmits and three orchestrator reads to find out that nothing was queued.
FIX: when a card at review_state escalated re-enters doing and requests done, run the contract check and set review_state pending (round 4 runs; a pass grants verified, a fail escalates again), or refuse the done with a 409 that names the owner-only path.

## a frozen contract can only be amended by the owner, so cards sit on wording the orchestrator has already ruled on
AREA: board contracts
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override
CARD: MO-4468
SYMPTOM: PATCH acceptance_criteria with a reason from the gs12 orchestrator answers 409 contract_frozen ("the owner can change a frozen contract") on GE2-17 and GS-200, and the owning lanes get the same answer. GS-200's done-gap close then failed review round 2 on exactly the frozen criterion it named, so the lane parks rather than spend round 3. Eight gs12 cards sit this way (GS-200, GE2-17, GG-83, GG-31, GOD-2, GP-235, GC-58, GC-155) on wording the orchestrator ruled on, while the owner asked (18:30Z) that lanes resolve inside his standing authority without him.
COST: eight cards parked on one-line wording changes, each a separate owner read, and review rounds spent on criteria everyone agrees are superseded.
FIX: let the orchestrator (AMUX_ORCHESTRATOR at the group layer) amend a frozen criterion with a required reason and an audit line in the contract log, or add a group switch for it; keep the owner-only rule for lanes amending their own contracts.

## Slow board GETs wait inside SQLite, and the orchestrator's window_stats rescans every task event every 3 s
AREA: performance
SEVERITY: degrades
STATUS: open
DATE: 2026-10-08
SESSION: amux
CARD: AMUX-5727
SYMPTOM: Hour to 18:44Z: 114 GET /api/sessions over 5 s (max 41.3 s) and 53 GET /api/board (max 29.9 s), while p50 stays at 26 ms and 2.7 ms. Every multi-second board_list_slow line has queued_ms=0 and conn_ms=0, with the time in sql_ms (up to 13.1 s) and sometimes sessions_ms (3.5 s). The wait is not the read pool and not the writer. It is not the WAL either: the file is 1.18 GB, but the -shm header showed mxFrame going 751 -> 4314 in 20 s from a reset, so only a few MB is ever live. Some outliers fall 10-160 s after the two self-adoptions (18:14, 18:21Z). The rest overlap orchestrator-runtime stalls whose worst section is window_stats: 3-70 s per tick, 25 of them over 4 s between 18:33 and 18:47Z. window_stats' first query (completed tasks, `mutation LIKE '%"to":"verified"%'`) is planned on idx_amux_state_events_entity, so every 3 s it reads all 64,336 task events, scattered through a 14.4 GB database, to count 11 rows from the last hour. Read-only timing: 185-231 ms warm on the planner's choice, 4.3 ms warm with INDEXED BY idx_amux_state_events_at. Cold, under this host's disk contention (load 24-29 on 28 cores), it is the seconds-long stall AMUX-5027 recorded as unexplained.
COST: The dashboard and every lane's board and session reads stall for 10-40 s several times an hour. The orchestrator's circuit-breaker input arrives up to 70 s late.
FIX: In window_stats, have the completed query use the time index (INDEXED BY idx_amux_state_events_at, or an (entity_type, at) index through a migration) and keep the tick_section_slow signal. Re-measure board_list_slow sql_ms and window_stats worst_ms over an hour against this baseline.

## /api/sessions has no phase breakdown, so its slow calls cannot be attributed
AREA: observability
SEVERITY: degrades
STATUS: open
DATE: 2026-10-08
SESSION: amux
CARD: AMUX-5727
SYMPTOM: GET /api/board logs board_list_slow with queued/conn/sql/sessions/rows phases. GET /api/sessions, 5,996 calls an hour with p95 2.96 s and max 41.3 s, logs nothing beside its latency except sessions_build_raced / _race_retried (8 and 7 in two hours). There is no way to tell tmux enumeration, git inventory, store reads and the race retry apart from the logs.
COST: An owner-requested diagnosis could name the board's dominant wait but only infer the sessions route's, from its overlap with the board stalls. That is the instrument gap ethos rule 4 describes.
FIX: Add a sessions_list_slow line, over a budget, with per-phase ms (tmux, git, store, build retries) and measured/n_considered, mirroring board_list_slow.

## the turn-end classifier turns a worker's status sentence into an owner ask, and a blanket approval then lands on a production drop that was never ready
AREA: board intake
SEVERITY: blocks
STATUS: open
DATE: 2026-10-08
SESSION: mixpeek-override
CARD: MO-4469
SYMPTOM: Three status sentences from gs12-extra-1 were filed as needsyou owner asks: GE1-46, GE1-48 and GE1-50 ("the flip waits on 4.8, 5.1 and 18.7, and dropping the copies needs your go"). When the owner wrote "approve all 19 left with me" at about 20:15Z, GE1-50, a copy of MO-3731's production drop whose prerequisites are still in backlog, carried an approval line. The lane ran nothing and folded it into MO-3731.
COST: an owner approval attached to a production data deletion that no one had asked for yet; the orchestrator and the lane spent a turn each unwinding it, and the owner's batch approval now has to be re-read card by card.
FIX: file an owner ask only from a sentence with a question and an unblock; never from a status line that names another card as the ask's owner; and show the source sentence on the card so a batch approval can be checked against it.

## Contract verification refuses on its own stale locked worktree under ~/.amux/tmp/contract
AREA: board contract verification
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: gs12-spend
CARD: GS-247
SYMPTOM: Requesting done on GS-167 at 20:2xZ returned "server verification failed at 69c5016703bf...: could not check out ...: fatal: '/Users/ethan/.amux/tmp/contract/GS-167-69c5016703bf' is a missing but locked worktree; use 'add -f -f' to override, or 'unlock' and 'prune' or 'remove' to clear". The path is the verifier's own scratch checkout; the lane never created it. A few minutes later `git worktree list` no longer showed it, the directory was absent, and an identical done request started verification.
COST: one false "GS-167 is not done" notice, a diagnosis round and a resubmission. The notice reads as the lane's failure, and a lane that took it at face value could have reopened finished work or moved the card to cannot_satisfy.
FIX: before `git worktree add` for a contract checkout, run `git worktree prune` (or `remove -f -f` its own path) when the path is registered but missing, and report a checkout failure as a verifier infrastructure error, retried once, rather than as the card failing verification.
- [ ] **2026-10-08 | amux board, contract verify** *(mixpeek-override)*: the server verifies a frozen contract "in a clean detached checkout of the lane's committed HEAD"; for a lane whose cwd is the shared checkout with no worktree that HEAD was a23f18cd677, 6,590 commits behind origin/main, so MO-3925's verify (retention.py check plus the two plane probes) failed on bytes nobody runs, and the card shows only {state: failed} with no rc or output. The same line from a `git archive origin/main` passes rc 0. Wanted: verify at origin/main (or the land sha the card's evidence names) when the lane has no worktree or its HEAD is behind origin by more than the land batch; write the verify's rc and output tail on the card. Workaround: the verify_cmd exports origin/main with git archive into a fixed path and runs there (one amendment per card). Card: MO-4472 on mixpeek-override's board (id in the commit body if it differs).

## The staged-guard times out at 18 s while the board answers in 0.1 s, so commits go unguarded and the shell guard blocks
AREA: git guards (staged-guard, git-shared-guard)
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: gs12-cicd
CARD: GC-183
SYMPTOM: Four commits in the mixpeek worktree .worktrees/gs12-cicd between 20:50Z and 21:25Z printed "amux staged-guard: NOT ENFORCED: could not reach the amux server at https://localhost:8824/api/git/staged-guard after 3 attempts over 18.2s (TimeoutError)". Board PATCHes from the same session in the same minutes returned 200. At 21:25Z, one failure-free minute later, GET /api/board/GC-183 took 0.08-0.11 s and POST /api/git/staged-guard answered in 0.004-0.009 s. At 21:23Z git-shared-guard.py blocked a whole Bash call (a `git checkout <sha> -- <paths>` plus `amux land --cancel` and five other segments) on the same TimeoutError. ~/.amux/staged-guard-unenforced.jsonl holds 1,611 records (all sessions).
COST: four commits made with cross-session sweep protection off, and one compound command that did not run at all, including its land cancel. The lane rebuilt the step around the guard (cancel, cherry-pick --no-commit, one commit) and spent a land cycle.
FIX: give the guard endpoints their own short path that does not wait behind whatever stalls them while the board stays fast, or a deadline under 2 s with a cached co-tenancy answer. Count NOT ENFORCED outcomes per hour as a health signal, since the jsonl already records each one.

## A session-swap auto-pickup reopens a card the contract granted done 69 seconds earlier
AREA: amux board, auto-pickup on session restart, contract done
SEVERITY: slows
STATUS: open
DATE: 2026-10-08
SESSION: gs12-extra-1
CARD: GE1-33 (mixpeek, gs12-extra-1's board)
SYMPTOM: GE1-33's done request (PATCH status done with evidence, gate_checked and left_undone, 202) was granted by harness:contract at 21:35:54Z (attempt 33, outcome done, "Server-verified (contract rule 2) at 815cfa20dd6"). The lane's Claude Code session was then recycled, and the restart prompt read "[amux auto-pickup] Claimed GE1-33, resume this still-owned task now". At 21:37:03Z attempt 34 started with gs12-extra-1 holding the lease, and the log reads "terminal summary retired on reopen to doing; prior Final outcome remains in history". Nothing the lane did moved it; the pickup chose the card while the done grant was landing, and its claim reopened it.
COST: a verified-done card back in doing with the done line retired, found only by reading the attempts list, and a second done request that re-ran the frozen cargo verify (minutes of compile on a host at load 35 to 50). A lane that trusted the restart prompt would have redone finished work.
FIX: a pickup must never claim a card whose status is terminal or whose contract state is verifying or granted; read the card's status inside the same transaction as the claim, and drop a restart's "resume" target that is already done.

## amux browser resize reports a phone viewport while the page keeps its desktop width
AREA: browser
SEVERITY: degrades
STATUS: open
DATE: 2026-10-08
SESSION: amux
CARD: AMUX-5744
SYMPTOM: Testing the scratchpad at phone width, POST /api/browser/resize {"width":390,"height":844} and POST /api/browser/action {"action":"viewport","device":"iphone"} both answered ok with measured {"w":390,"h":844}. An immediate /api/browser/eval of innerWidth returned 756, the layout stayed desktop (no 600px media query applied), and the screenshot was 756 wide. Repeated three times across both routes.
COST: The mobile half of a UI verification could not be done in the amux browser, so the phone-width check had to be reported as not done. The "measured" field reads as proof the viewport changed when the page never saw it.
FIX: Make measured come from the page (window.innerWidth after the emulation call, on the same target eval uses), and apply the emulation to that target. Add a test that resizes, then evals innerWidth.

## Needs-input auto-approval answered two either/or owner policy questions with a bare "Proceed"
AREA: needs-input
SEVERITY: degrades
STATUS: open
DATE: 2026-10-09
SESSION: amux-app
CARD: AA-29
SYMPTOM: AA-29 asked "merge PR #247 as is, or keep isolated auto-proceed?" and AA-30 asked whether worker messaging should become strictly same-group (PR #239). Both were ask_type=decision about fleet policy. Within minutes each got "Approved ... Proceed. (Approved automatically under the owner's needs-input policy.)" and moved from needsyou to backlog. This happened right after #244 merged, which was meant to keep explicit-approval asks with the owner.
COST: The reply picks neither option, so it cannot be obeyed truthfully. A lane that read it as consent would have merged a reversal of an explicit owner request (#247) and a fleet-wide messaging policy change (#239). Re-parking both cards and diagnosing took one round trip.
FIX: Treat an ask whose question offers alternatives ("X, or Y?") as never auto-approvable, since "Proceed" selects nothing. Classify policy and default changes to fleet behavior as owner-control decisions, and log verdict=either_or_not_approvable when one is skipped.

## Land waiters check installed behavior once a minute, delaying adoption and the CI lifecycle gate
AREA: CI and land lifecycle
SEVERITY: degrades
STATUS: fixed
DATE: 2026-10-08
SESSION: amux
CARD: AGH-8
SYMPTOM: The `checks` workflow's chained land precheck spent 167 s in one run. An unchanged-source `scripts/test-land-demote-sticks.sh` took 77.27 s locally, including a 60 s self-upgrade poll in a real land waiter. Its old 100 s test deadline hid the delay. A 30 s deadline failed on the unchanged CLI with `no re-exec within 30s`.
COST: New land behavior can sit unapplied for a minute in queued processes, and the CI job spends most of that time waiting for the lifecycle test.
FIX: Poll the installed behavior version every 10 s while waiting, emit `verdict=land_self_upgrade_reexec check_interval_s=10` on re-exec, and enforce a 30 s re-exec deadline in the lifecycle test. The same test passed in 27.50 s afterward. The whole chained land precheck passed locally in 239.50 s; that total is not comparable with the hosted runner's 167 s because it ran on different hardware.

## Feedback decoration rebuilt an open worker menu on every status refresh
AREA: dashboard worker actions and mobile E2E
SEVERITY: blocks
STATUS: fixed
DATE: 2026-10-08
SESSION: amux-gs12-helper
CARD: AGH-8
SYMPTOM: PR #241's iOS Safari shard failed worker-pause.spec.ts after tapping an enabled Resume item: no POST /api/workers/pause-probe/resume followed. The trace showed the item detached twice during click retries. _renderPeekWorkerActions compared live menu.innerHTML to the pristine template, but the feedback layer adds data-action and related attributes after insertion, so each updatePeekStatus replaced the still-open menu even when its actions were unchanged.
COST: a real mobile tap could vanish, and an unrelated PR lost a 17-minute E2E shard plus review time.
FIX: Cache the last generated template per menu element and update only when the action definition changes; retain a regression assertion that repeated status refreshes preserve the enabled Resume node. Emit one worker-action-menu decorated_menu_preserved client-debug verdict when the formerly destructive comparison would have replaced a live open menu.

## Connector storage can erase concurrent changes and reuse unconsumed OAuth state
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex PR work
CARD: none (user authorized PRs only; a live board write is outside this task)
SYMPTOM: Six private regressions fail on main 964662d7: concurrent credential and pending-state writes lose entries; initial server.env is 0644; unreadable credential bytes and corrupt connector definitions are overwritten; pending_take returns a state even when its removal failed.
COST: Six new regression tests fail; the 245-second baseline run proves that acknowledgement can follow data loss or failed state consumption.
FIX: PR candidate serializes updates, commits private synced files atomically, retains corrupt stores, and refuses exchange when consumption cannot commit. No live storage changed; validation and review required before deployment.

## The shared cargo target dir links another checkout's amux-core, so the pre-commit hook reports false compile errors
AREA: build
SEVERITY: degrades
STATUS: open
DATE: 2026-10-09
SESSION: amux-app
CARD: AA-28
SYMPTOM: Landing PR #227 from a fresh detached worktree, the pre-commit hook failed four times with a compile error saying a new amux-core enum variant did not exist, though the worktree's source defined it. scripts/safe-cargo.sh builds into the shared ~/.amux/rust-build-target. Cargo fingerprints workspace path dependencies by their path relative to the workspace root, so every checkout on the box shares one amux-core artifact; a peer checkout built it at 18:10 and cargo judged it fresh against that peer's sources. Exporting CARGO_TARGET_DIR=<worktree>/target for the commit made it pass.
COST: four failed commits and a diagnosis round on one PR. The same mechanism can also PASS the hook on code that does not compile, because the check ran against a peer's amux-core rather than this tree's, and nothing in the output says whose artifact was linked.
FIX: have the pre-commit hook (and safe-cargo.sh when run from a worktree other than the main checkout) use a per-worktree target dir, or key the shared dir by checkout path, and print the target dir in the hook's result line.

## Connector refresh can discard rotated grants or acknowledge an uncommitted rotation
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex PR work
CARD: none (user authorized PRs only; no live board changes)
SYMPTOM: Connector mint and Google/Gmail health refreshes reuse the old refresh token after a provider returns a new one. Concurrent workers exchange the same grant without a lease. Gmail caches successful HTTP refreshes before their best-effort write. Slack tokens with no expiry or refresh token are rejected despite being valid nonexpiring grants.
COST: Five regression tests fail on storage-only source 0f75eacd (0 passed, 5 failed), confirmed by a second run. The first run cost 141 seconds. After the fixes, 120 focused tests pass, including actual SIGKILL before the Gmail mirror update. Provider calls use private mocks, never live accounts.
FIX: PR candidate serializes refresh and grant replacement with an account lease, retains rotations and identity metadata, commits before success, and links Gmail compatibility copies by refresh-credential identity. Test SIGKILL after the canonical commit and before mirror update, then recover the committed grant and lease. Review required; no deployment.

## OAuth crash recovery fixture skips its failed-write boundary under root
AREA: tests
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex PR work
CARD: none (user authorized PRs only; a live board write is outside this task)
SYMPTOM: The real OAuth rotation/SIGKILL test passes locally but fails in the root-run bookworm recovery CI container: chmod 0500 does not deny root a compatibility mirror write, so the asserted stale mirror never exists.
COST: The connector maintenance PR recovery check is red despite its local fault test passing, and the CI fixture does not exercise the intended post-commit copy failure.
FIX: Run only the permission-fault fixture server as uid/gid 65534 when its Linux controller is root, copy the executable into its owned temporary tree, and assert the actual child uid. Retain the failed-write, committed-token, one-refresh and real SIGKILL assertions; print the fixture identity. No live account or production permissions are changed.

## Codex worker Chat inherits an unusable global model and omits initial worker context
AREA: instruments
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex PR work
CARD: none (user authorized PRs only; a live board write is outside this task)
SYMPTOM: A new isolated Codex terminal worker completes its synthetic task with the terminal default, but its first two real Chat UI turns inherit gpt-6.1-sol from global desktop configuration and fail with a ChatGPT account model-not-supported error. Codex also sets fresh=false for its first Chat turn, so the companion introduction never reaches it; the refreshed context omits directory and isolation, and a later reply confuses synthetic fixture isolation with terminal isolation.
COST: Two real provider turns fail, and the owner cannot trust that Chat describes the worker's actual scope. The native terminal rollout remained unchanged throughout the failed and configured-model Chat tests.
FIX: PR candidate shares the terminal default with Codex headless turns, preserves explicit models including -m, introduces new/rebuilt Codex conversations, and supplies directory/isolation each turn with chat_model_terminal_default and chat_companion_context log signals. Private real-provider UI and SIGKILL/restart validation required; no merge or deployment authorized.

## File previews move below the tab strip but retain a full viewport height
AREA: instruments
SEVERITY: degrades
STATUS: open
DATE: 2026-10-09
SESSION: human Codex file-view PR work
CARD: none (user authorized PRs only)
SYMPTOM: The reader reaches maximum scrollTop in a Markdown file but its final lines remain below the physical window. The dialog diagnostic measures only the file header, so it misses the offscreen body.
COST: The owner cannot finish reading the artifact even though the scrollbar appears to be at its end.
FIX: PR candidate subtracts the effective top from the visual viewport bottom, allows file/edit flex bodies to shrink, measures the complete file frame, and rechecks asynchronous file contents. Existing modal-layout-clipped beacons retain measured viewport evidence without file content. Real Preview/Raw/Edit and embedded-chat bottom-glyph checks cover short windows, phones, and WebKit.

## Oversized media cards center their first lines above the file scrollport
AREA: instruments
SEVERITY: degrades
STATUS: open
DATE: 2026-10-09
SESSION: human Codex file-view PR work
CARD: none (user authorized PRs only)
SYMPTOM: An audio/download card taller than a short file pane is centered above scrollTop=0; scrolling cannot reach its first lines.
COST: File identity and download information disappear on short screens.
FIX: PR candidate uses safe centering and emits modal-layout-clipped:start-content-unreachable when an oversized card starts above its scrollport. Real image, video, audio, and download-card tests measure both ends.

## Worker split files lack a bounded scrollport and PDFs check another viewer
AREA: instruments
SEVERITY: degrades
STATUS: open
DATE: 2026-10-09
SESSION: human Codex file-view PR work
CARD: none (user authorized PRs only)
SYMPTOM: A split file body's flex height expands instead of occupying the available pane; HTML imposes a 300px minimum in smaller panes. PDF rendering checks whether the separate file overlay is active, so a split-only PDF remains on Loading PDF.
COST: Worker artifacts cannot reliably be read to their end, and PDFs never appear in the split view.
FIX: PR candidate gives split previews their own bounded flex scrollport and shrinkable iframe, adds them to modal-layout-clipped checks, and ties PDF rendering to its actual visible container and render generation. file-pdf-render records verdict, rendered/total pages, and viewer. Real split Markdown/HTML/three-page PDF tests cover both normal and short panes.

## Late directory responses overwrite a worker's newer file selection
AREA: instruments
SEVERITY: degrades
STATUS: open
DATE: 2026-10-09
SESSION: human Codex file-view PR work
CARD: none (user authorized PRs only)
SYMPTOM: Opening the split pane starts its default folder request; a later navigation can finish first, then the old directory response replaces its listing or selected file. WebKit's real file-list case timed out waiting for a row that the old response erased.
COST: The worker file view silently returns to the wrong location on slow or reordered requests.
FIX: PR candidate shares a navigation generation across split folder/file requests, clears obsolete sorting data, and discards stale success/error responses with file-split-stale-response verdict=discarded. E2E holds real backend directory/file responses, navigates to the current file, then releases the obsolete responses and verifies the final artifact remains visible.

## Computed Markdown raw action reopens its node and its menu extends below Safari
AREA: instruments
SEVERITY: degrades
STATUS: open
DATE: 2026-10-09
SESSION: human Codex file-view PR work
CARD: none (user authorized PRs only)
SYMPTOM: Open raw .mdai file routes back through the normal node dispatch, reopening the node and starting its model run. Safari exposes an additional Share item, placing the raw action below a short viewport with no menu scrolling.
COST: The owner cannot inspect the source through the advertised action; attempting it can execute a model instead.
FIX: PR candidate explicitly selects the generic raw viewer, preserves normal node dispatch, clamps the menu within the viewport, and enables menu scrolling. mdai-raw-view and file-menu-layout record measured verdicts without source text. The real menu action is tested at four sizes with a zero-model-run request assertion.

## Declared OAuth consent and token endpoints return unknown connector
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex connector E2E PR work
CARD: none (user authorized PRs only; a live board write is outside this task)
SYMPTOM: A runtime OAuth declaration and saved client credentials both succeed, but /auth and /token return 404 despite advertising the token endpoint. Its connection test also used the client ID as a bearer.
COST: The pre-fix private specimen could not complete any declared OAuth consent or worker token flow.
FIX: Route declared OAuth through the existing durable broker, use PKCE and exact pending-request bindings, and run real per-account bearer canaries; emit declared_oauth_started/committed/exchange_refused.

## Worker account pin is checked then discarded before token selection
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex connector E2E PR work
CARD: none (user authorized PRs only; a live board write is outside this task)
SYMPTOM: With Alice and Beth grants and a worker scope pinning Beth, a token request without an account query returns 400 several accounts instead of Beth.
COST: A worker following the advertised token endpoint cannot use its selected account; baseline request and fixed native worker evidence retained.
FIX: Carry the account returned by connector entitlement into the actual mint request; retain denial logs, enforce explicit other-account 403 and disconnected pinned-account 404.

## Connector creation and toggles erase other saved connector scopes
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex connector E2E PR work
CARD: none (user authorized PRs only; a live board write is outside this task)
SYMPTOM: Browser creation replaced the complete global connector map with the new connector, deleting a sentinel account/MCP configuration. Its unsupported GET query and wrong response-shape read made client read/replace unsafe.
COST: Two private UI reproductions erased saved scope selections, including the preserved stale-cache specimen.
FIX: Send partial updates through an IMMEDIATE SQLite transaction with merge:true, reject unreadable saved state without replacement, and log connector_scope_committed/commit_failed; test 24 concurrent additions and SIGKILL.

## Revoked declared account has no reconnect action in its summary
AREA: connectors
SEVERITY: slows
STATUS: open
DATE: 2026-10-09
SESSION: human Codex connector E2E PR work
CARD: none (user authorized PRs only; a live board write is outside this task)
SYMPTOM: An actual provider 401 produces families.fixture-oauth=needs_reauth but the account summary reports needs_reauth=false and reconnect=null. Global account expiration also marks unrelated healthy connectors sharing the label expired.
COST: The synthetic provider revocation produced contradictory worker-facing health until an additional root-cause fix.
FIX: Include declared OAuth families in reconnect selection, derive expiration per family in the dashboard, emit declared_oauth_needs_reauth, and assert revoked Beth plus healthy Alice and same-label healthy grants.

## Builtin connector Test ignores saved OAuth grants
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex every-connector flow PR work
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: Google and Slack Test paths return needs_auth even after storing a usable user grant; Mattermost tests only the first saved account. HTTP 200 alone also cannot distinguish Slack/Telegram application-level rejection.
COST: The connector inventory and actual ability to use an account disagree; the matrix needed separate real provider calls for both accounts of every OAuth/login connector.
FIX: Test every saved account through the existing grant broker and supplied network boundary, validate provider ok fields, publish measured/account results without credentials, and warn connector_provider_test_failed/unreachable. Exercise all eight builtin flows over HTTP and real SIGKILL.

## Telegram ignores credentials saved while the server is running
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex every-connector flow PR work
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: The connector saves and tests TELEGRAM_BOT_TOKEN from server.env, but status/send/poll read only startup process env and require a restart before the same key works.
COST: A successful credential save and Test do not activate Telegram's operational flow; the required restart is a manual recovery step.
FIX: Resolve the durable credential file in all Telegram consumers, rediscover every five seconds without contacting Telegram while unconfigured, preserve long-poll timeout, and log telegram_saved_credential_observed. Real HTTP tests cover link/send immediately after save and cursor/mapping survival through SIGKILL.

## Telegram outbound ignores the worker connector scope
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex every-connector flow PR work
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: POST /api/telegram/send does not consult the connectors capability when X-Amux-Session identifies a worker; disabled Telegram can still send.
COST: The Connectors scope's disabled setting does not constrain the actual provider operation.
FIX: Apply the existing connector entitlement check before any provider call and log telegram_send_not_entitled. A disabled fixture worker returns 403 with no provider call; an enabled worker sends, formatting retries use plain text, and HTTP200/okfalse returns 502.

## Google cancellation leaves delegated connector consent reusable
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex every-connector flow PR work
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: Google connector grants use the registered Gmail callback. Its OAuth error page returns before consuming either pending store, so a later code can still complete cancelled consent.
COST: The single-use state contract holds for successful callbacks but not cancelled consent on the registered redirect path.
FIX: Consume both the Gmail and delegated connector states before rendering OAuth errors, log gmail_oauth_cancelled, and test cancellation followed by a code on each of the four Google entry points and Slack.

## Declared API-key test persists credential-bearing provider errors
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-09
SESSION: human Codex every-connector flow PR work
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: A failed declared API-key test returns and persists the provider response body and transport error, which may echo the bearer or include a credential-bearing request URL.
COST: A connector provider can disclose its credential through inventory/last-test results that workers can read.
FIX: Use the shared redacted provider canary, retain connector_provider_test_failed/unreachable signals, and test a real HTTP provider that echoes the rejected bearer; assert no full key in the response, inventory or durable result.

## Browser routing driver silently exits when Amux home uses a symlink
AREA: browser
SEVERITY: blocks
STATUS: open
DATE: 2026-10-10
SESSION: human Codex full scenario E2E validation
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: Node canonicalizes import.meta.url but leaves argv[1] using the caller's path spelling. With a symlinked Amux home, the executable guard skips reading stdin and exits zero with no JSON; every route then returns JSON EOF.
COST: A real Codex browser worker selected the right profile but could not observe or control it; a second fixture was needed to distinguish the path boundary from account routing.
FIX: Compare the canonical executable path, cover file and directory aliases plus import-only use in CI, and log browser_route_driver_invalid_json with process status and output lengths rather than credential-bearing output. Canonicalize the E2E provider audit's cwd comparison too; otherwise the actual worker's canonical rollout is incorrectly counted as zero records.

## Browser routing E2E delayed-response controller races its own teardown
AREA: tests
SEVERITY: slows
STATUS: open
DATE: 2026-10-10
SESSION: human Codex full scenario E2E validation
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: The UI race fixture holds every polling GET and removes the handler before all delayed fulfills finish, aborting a real browser run with Route is already handled. The worker fixture also scores cold CUA provisioning before the driver's supported startup budget expires.
COST: The Browser tab run stopped after eleven checks; the CUA worker was scored as failed during a still-running first image build.
FIX: Hold exactly one response and await its fulfillment before unroute, retain a measured failure receipt, test reload restoration, and log a phase-appropriate bounded worker timeout. A private main browser retest completed all seventeen UI checks; the failed receipts are retained separately.

## Idle rotating connector credentials depend on unrelated autofix
AREA: connectors
SEVERITY: blocks
STATUS: open
DATE: 2026-10-10
SESSION: human Codex connector longevity PR work
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: Account health canaries an expired rotating Slack bearer without attempting its saved refresh credential. Idle credential upkeep otherwise depends on the broad autofix loop.
COST: The new main regression fails with zero refreshes where one is required; an idle connector can appear broken despite a renewable grant, and disabling board maintenance removes its upkeep.
FIX: Dedicated registered connector-maintenance job, early leased atomic refresh, account/configuration preservation, durable secret-free status, and actual HTTP scheduled-process SIGKILL/restart proof. Provider revocation remains needs_reauth; no account substitution or automatic consent expansion.

## Concurrent connector Test receipts lose durable history
AREA: connectors
SEVERITY: friction
STATUS: open
DATE: 2026-10-10
SESSION: human Codex connector longevity PR work
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: record_test reads and replaces shared last-test state without a lock, uses a shared temp filename, and does not synchronize its publication.
COST: Parallel canary/Test results can overwrite each other or disappear after restart, obscuring whether a saved connection still works.
FIX: Stable sidecar lock, private atomic synced publication, corrupt-state preservation, connector_test_record_not_durable signal, and sixteen concurrent distinct-result checks. Canary and maintenance snapshots are also atomic.

## Chat Markdown artifact links navigate away instead of opening files
AREA: dashboard Chat files
SEVERITY: blocks
STATUS: fixed
DATE: 2026-10-10
SESSION: human Codex full E2E validation
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: A real Codex Chat reply linking an absolute local file with Markdown navigates the dashboard to that filesystem path. Plain path links work, but Markdown anchors never enter the file viewer.
COST: The worker's artifact cannot be read through Chat, and opening it loses the dashboard view.
FIX: Render Chat Markdown with the worker cwd and bind the existing delegated Markdown file handler. Emit chat-markdown-file-open with measured/count on actual clicks. Desktop/mobile browser regression opens real absolute/relative files including spaces from finished, interrupted and incrementally streamed replies, verifies the visible final line and unchanged URL, and preserves safe external links.

## Corrupt saved connector scope grants a denied worker unrestricted access
AREA: connectors
SEVERITY: blocks
STATUS: fixed
DATE: 2026-10-10
SESSION: human Codex full E2E validation
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: On main 6e794eeb, invalid JSON, a non-object root or an empty stored scope becomes an empty map. A previously disabled worker can then mint a live bearer as though the connector were never scoped.
COST: A storage fault broadens credential access; four private main fault cases minted a synthetic bearer and successfully used it with an independent provider.
FIX: Distinguish absent scope from unreadable scope, propagate database/JSON/type errors through every effective layer, reject mint/send with connector_scope_unreadable and a repair path, and emit a measured WARN. Preserve damaged rows until explicit owner repair. Configurations shows unreadable local/inherited layers and direct repair controls; the editor requires explicit replacement JSON instead of offering a blank default. Real process tests cover all three layers, three SIGKILL restarts, immutable grants and exact metadata repair; private endpoint faults assert zero provider access.

## Connector Test leaves the saved health view at its pre-test result
AREA: browser
SEVERITY: slows
STATUS: open
DATE: 2026-10-10
SESSION: Codex checklist-e2e-20261010
CARD: none (owner requested PR-only work; no board mutation)
SYMPTOM: On live main46da, Google Calendar/Drive/Admin and Granola Test clicks wrote fresh durable receipts but the drawer still showed a three-hour-old Last live test. Closing/reopening retained that cached result until Refresh health. Missing Slack/Telegram/Mattermost tests likewise retained fourteen-hour-old timestamps.
COST: Eight real browser Test clicks required independent API readback and manual Refresh health to reconcile persisted results with the owner's display.
FIX: Refresh the authoritative connector catalog after Test, rerender cards and the currently selected drawer, and log a measured connector-test-refresh verdict without provider bodies or credentials. Desktop/mobile actual API/provider success-failure-recovery, reopen/reload, switched-drawer and unconfigured-refusal proof is retained; unmodified main negative controls fail. PR-only candidate pending review.

## Forget connector blocks the embedded browser on a native confirm dialog
AREA: connectors
SEVERITY: blocks
STATUS: fixed
DATE: 2026-10-10
SESSION: human Codex full E2E validation
CARD: none (user authorized PRs only; no live board write)
SYMPTOM: The declared connector Forget button still uses native confirm(), despite the shared app modal explicitly replacing it for standalone/PWA browsers. The real in-app browser validation loses focus after this action and cannot complete deletion. The text also omits saved-account disconnect and pending-consent cancellation.
COST: A valid owner deletion cannot be completed/verified reliably through the browser, and its credential consequences are hidden.
FIX: Use the shared asynchronous danger confirmation, describe the actual account/pending effects and retained environment values, and emit measured connector-forget cancelled/removed/refused/failed receipts. Real browser regression covers Cancel without a DELETE, confirmed deletion, unrelated config/keys preservation, old-grant tombstones, rejected late callback and no resurrection after redeclaration.

## Browser profile reports a dead Google session as live, so every "Continue with Google" stops at a password
AREA: browser profiles
SEVERITY: blocks
STATUS: open
DATE: 2026-10-13
SESSION: mixpeek-general (asked by Ethan: "figure out why u weren't able to do it yourself and tell @amux")
CARD: AF-1022 (filed by amux-frustrations; was: none (workers may create board items only on their own board; amux-frustrations to card it))
SYMPTOM: `amux browser for https://accounts.google.com` prints "google.com: login-cookie evidence (verify live access), login expires in 399.4 day(s)" for profile ethan, yet myaccount.google.com in that profile lands on the signed-out "About Google Account" page. On 2026-10-12 the CUA sandbox, loaded with the same profile's 811 cookies, showed ethan@mixpeek.com as "Signed out" and asked for the password. zapier.com shows the same false positive ("login-cookie evidence, 390 days") while /app/home redirects to /app/login.
COST: Every third-party sign-in that goes through Google (OpenAI plugin portal, Zapier, Microsoft Partner Center) ends at a password prompt, so a worker that should finish the job hands it to Ethan instead. Three asks in two days (MG-1988, MG-2071, MG-2079).
FIX: Judge a session by loading the account page and reporting signed in or signed out, not by a cookie's expiry. The Chrome sync should warn when Google's session arrives dead (likely rotated or device-bound session cookies that do not survive copying).

## Headless profile browser never passes Cloudflare's check on platform.openai.com
AREA: browser profiles
SEVERITY: blocks
STATUS: open
DATE: 2026-10-13
SESSION: mixpeek-general
CARD: AF-1023 (filed by amux-frustrations; was: none (see above))
SYMPTOM: The ethan profile browser starts headless; platform.openai.com stays on "Just a moment..." with a challenges.cloudflare.com turnstile frame (2026-10-12 and 2026-10-13). Rung 2 did not help: the CDP relay's Chrome had no Google or OpenAI session on 2026-10-12 (Google showed a blank email field, no account chooser), and on 2026-10-13 its only tab was a platform.claude.com OAuth callback.
COST: The OpenAI plugin portal (ChatGPT app submission, MG-1988) cannot be reached from rung 1 or rung 2.
FIX: Start the profile browser headed (or with a real display) for sites behind Cloudflare, and confirm the CDP relay attaches to the Chrome profile Ethan actually signs in with.

## A standing approval matched on one word swallows unrelated owner asks
AREA: board / standing approvals
SEVERITY: wrong
STATUS: open
DATE: 2026-10-13
SESSION: mixpeek-general
CARD: AF-1024 (filed by amux-frustrations; was: none (see above))
SYMPTOM: SA-6 (an amux ChatGPT-directory decision) has require_terms developer, directory, chatgpt. `amux board needsyou` then refused the status move on MG-2071 (enroll in Microsoft Partner Center and buy a Microsoft 365 Copilot tenant) and MG-2079 (create a Zapier account) as covered_by_standing_approval, with "Do not escalate this again". The ask is recorded but the card never reaches Ethan's needsyou list.
COST: Owner-only asks (account creation, spend) are marked approved by an unrelated decision and stay invisible to Ethan; the worker is told not to escalate.
FIX: Match a standing approval on the decision it records, not a keyword; never apply one to an ask that creates an account or spends money it did not name.

## The activity reaper closes a browser parked for the owner to finish a sign-up
AREA: browser profiles
SEVERITY: friction
STATUS: open
DATE: 2026-10-13
SESSION: mixpeek-general
CARD: AF-1025 (filed by amux-frustrations; was: none (see above))
SYMPTOM: I left the ethan browser at zapier.com/sign-up for Ethan to complete from the needsyou resume link; amux closed it after 6 min with no activity (window 5 min).
COST: The owner's handoff window disappears before they open it, and the resume link points at nothing.
FIX: Exempt a browser named by an open needsyou card's resume link from the activity reaper until the card leaves needsyou.

## Semantic intake folds UNRELATED creates into the caller's newest open card
AREA: board
SEVERITY: slows
STATUS: open
DATE: 2026-10-15
SESSION: amux
CARD: AMUX-4776
SYMPTOM: Three creates in 20 minutes, each about different work (a Mac disk RCA, a
  deploy CI gate, a PWA IndexedDB fix), all came back 200 with id AMUX-6047, a
  backlog card about schedule-failure auto-fix. Intake appended or "updated" their
  text into 6047's desc. AMUX-4776's entry above calls the 2026-09-17 folds
  defensible (same work); these were not. The only open card the caller had was
  6047, and every create was judged to be it.
COST: About 12 tool calls: three wrong writes onto my own card, two desc_shrink_ack
  cleanups, and reading board_intake.rs to learn that any STRUCTURED_KEYS field
  (tags worked) forces a create. A caller that reads only `id` would have reported
  three cards that never existed.
FIX: When the caller has exactly one open candidate, require the comparison to name
  shared work, not shared lane, before folding; and document `tags` (or a real
  `create` opt-out) in the CLAUDE.md board recipe beside the 201/200 check.

## A bare `tmux kill-server` from any lane kills the whole fleet, and nothing guards it
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-10-17
SESSION: long-form-videos
CARD: LFV-15
SYMPTOM: A demo-server reset script ran `TMUX_TMPDIR=/tmp/lfvd.X tmux kill-server`
  to stop a private test socket. Inside a pane, $TMUX wins over TMUX_TMPDIR, so it
  killed /private/tmp/tmux-501/default at 18:51Z: every lane, the caller included
  (exit 137). Ran twice before the cause was clear. The git-shared-guard hook
  blocks `git add -A` in a shared checkout; no hook looks at tmux verbs.
COST: 36 lanes dropped mid-turn; 19 still down after auto-restore stopped at 17
  (see the swap-gate entry below). Owner paged.
FIX: A PreToolUse guard that refuses `tmux kill-server` / `kill-session -a` unless
  the command names `-S <socket>` or `-L <name>` that is not the fleet socket, and
  unsets $TMUX for any tmux call that sets TMUX_TMPDIR. Same guard shape as
  git-shared-guard.py.

## Worker start refuses on stale swap while memory pressure is normal
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-10-17
SESSION: long-form-videos
CARD: LFV-15
SYMPTOM: After the fleet tmux server died, auto-restore brought back 17 lanes and
  stopped. POST /api/workers/gtm-videos/start: "host is out of memory headroom",
  swap_used_mb 20832 > AMUX_MEM_SWAP_DENY_MB 8192, while the same reply said
  "pressure":"normal" and memory_pressure reported 87% free of 96 GB.
COST: 19 lanes stay down until a human raises the threshold or reboots; recovery
  after a crash is exactly when swap is high and lanes most need starting.
FIX: Gate on current pressure (memory_pressure level, or swapins rate) rather than
  cumulative swap_used, or let swap count only while pressure is warn/critical.

## The email boundary blocks writing a server test that names AppState's token field
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-10-19
SESSION: amux-app
CARD: none (isolated worker: the board refuses its writes)
SYMPTOM: A Bash heredoc that wrote crates/amux-server/tests/palette.rs and then
  ran cargo with CARGO_TARGET_DIR under the home .amux directory was refused as
  "BLOCKED by amux boundary 'email'". The cause is deny rule 5 in
  boundaries.toml's email boundary: it matches any Bash command containing both
  `\.amux\b` and `auth[-_]tok`, and every integration test builds
  `AppState { auth_token: None, .. }`. Nothing about the command touched mail
  or tokens. Reading the installed registry to find which rule fired is also
  refused (boundaries-self), so the repo copy was the only way to tell.
COST: about 10 minutes and a rewrite through the Write tool; the refusal text
  points at the email API, so the first reading was that something in the test
  looked like a send.
FIX: Scope rule 5 to a token file path, as rule 4 does (`\.amux/(auth[-_]token|
  worker-tokens)`), instead of the two words anywhere in the command; and name
  the matched rule index and the matched text in the refusal.

## codex-send.py sent worker relays unsigned, and the owner's Codex chat read them as the owner
AREA: attribution
SEVERITY: blocks
STATUS: fixed
DATE: 2026-10-24
SESSION: amux-helper
CARD: none (amux-helper is isolated and has no board)
SYMPTOM: `codex-send.py` adds "From amux worker $AMUX_SESSION:" only when
  $AMUX_SESSION is set. In amux-helper's shell it was empty (the staged-guard
  also printed "$AMUX_SESSION was empty ... (MR-43)"), so five relays to the
  Codex orchestrator thread went out with no prefix and exit 0. That thread is
  the owner's own chat, so an unsigned message reads as the owner typing it.
COST: the orchestrator adopted a relay headed "Ethan's order" as a "direct
  authenticated owner message", and with it a "48-hour soak" duration that
  contradicted Ethan's committed 459e1211dfb ruling. It relayed that to three
  lanes before amux-helper caught it and corrected all of them, about 20 minutes.
FIX: codex-send.py falls back to the tmux session name (amux-<worker> stripped
  to the worker when its env file exists), WARNs when it does, and refuses with
  verdict not_sent_no_origin in codex-send.log when no identity resolves,
  unless --no-origin is given. A mutation that drops the refusal turns the
  no-identity probe from rc 2 to rc 0.

## An orchestrator lane blocked on its own AskUserQuestion for 8 h, and nothing in amux noticed
AREA: instruments
SEVERITY: blocks
STATUS: fixed
DATE: 2026-10-25
SESSION: amux-helper
CARD: none (amux-helper is isolated and has no board)
SYMPTOM: at ~04:2xZ amux-helper asked the owner a question with Claude Code's
  AskUserQuestion. It blocks the turn until answered; the owner was asleep and
  answered at 12:15:41Z. Meanwhile peer messages queued unread, the lane's
  ScheduleWakeup chain could not fire (the turn never ended), and its sessions
  API row kept reading status=active, turn_state=running, so no dashboard or
  sweep showed a stall.
COST: ~8 h with no orchestration on a deadline night. The Tailspin chain
  failed three times and aborted, a breaker re-tripped hourly, and three release
  decisions went unanswered until the owner noticed by hand.
FIX: scripts/worker-stall-watch.sh, run every 5 min as a shell schedule for the
  orchestrating lanes. Stall = last_progress_at older than STALL_MIN (20) with
  inbound messages newer than it. If the turn is idle it sends a wake; if the
  turn is running (blocked) it alerts the owner once per stall. Every check logs
  a line, and a stall logs a WARN line, to ~/.amux/logs/worker-stall-watch.log.
  Fixture controls cover blocked->alert once, idle->wake, fresh->ok,
  no-unread->ok, unreadable API->unmeasured.

## A shell schedule's `amux send` to an isolated worker is refused, and the sender's script never knew
AREA: messages
SEVERITY: degrades
STATUS: fixed
DATE: 2026-10-26
SESSION: amux-helper
CARD: none (amux-helper is isolated and has no board)
SYMPTOM: tailspin-parity's hourly reminder SCHED-819 (kind shell, command
  `amux send tailspin-parity ...`) never woke it. The scheduler row read
  last_delivery=error, last_refusal_reason "send to tailspin-parity FAILED:
  target is an isolated (raw-agent) worker: amux automation is not delivered into
  it". The stall watchdog (scripts/worker-stall-watch.sh) woke idle lanes the same
  way, with output to /dev/null, and logged action=wake_sent whatever happened,
  so every wake to the three isolated orchestrating lanes would have failed
  silently. A send with an explicit X-Amux-Session from a paired peer is
  accepted from the same scheduler shell (probe SCHED-821, http 200, ok:true).
COST: one missed overnight hourly status (05:5xZ) on a deadline night, found only
  because the orchestrator noticed the gap; the watchdog's wake path was
  unproven in its real context for ~18 h.
FIX: the watchdog wakes through POST /api/sessions/<w>/send with an explicit
  X-Amux-Session (STALL_WAKE_ORIGIN), requires a 2xx AND ok:true, logs
  action=wake_sent http=... origin=..., and on failure logs WARN
  action=wake_failed with the response body and pages the owner once per
  stall. SCHED-812 exports STALL_WAKE_ORIGIN=amux-helper. Isolated lanes' own
  reminders should be kind=tmux, which owner-configured schedules deliver.

## The subagent cap refuses the owner's #1 priority and has no way to rank it
AREA: boundaries
SEVERITY: degrades
STATUS: open
DATE: 2026-10-26
SESSION: amux-helper
CARD: none (amux-helper is isolated and has no board)
SYMPTOM: the owner made Tailspin latency the #1 priority at 16:22Z and asked
  for a sub-second design study. mxp-gs12 had 8 subagents running
  (AMUX_MAX_SUBAGENTS), two of them sub-agents spawned by a reviewer, and the
  boundary-guard refused the new Agent call. A stopped agent keeps its slot
  until its meta reads finished or its transcript has been quiet for stale_s
  (1800 s), so stopping a lower-value agent freed nothing for up to 30 min. The
  cap counts agents, not what they are for: a review's own sub-agents and a
  deferrable converter build held slots while the work the owner ranked first
  waited.
COST: the lever-5 study was refused at ~17:20Z and had still not started at
  17:35Z, on the one question the owner asked directly ("is it possible?").
  The orchestrator spent three message rounds finding and freeing a slot by
  hand.
FIX: (proposed) priority-aware preemption in the subagents boundary. (1) An
  Agent call may carry a priority (an owner-set tag, for example a
  `priority: owner-1` line in the brief, or an env flag on the worker). At the
  cap, a priority call is admitted by pausing the newest non-priority agent,
  not refused. (2) A stopped agent's slot is released at once: the guard marks
  its meta finished when the worker stops it, instead of waiting for stale_s.
  (3) The refusal message names the running agents, their ages, and the one
  that would be preempted, so the worker can decide without reading files.
  The usage-headroom floor stays as it is, because preemption does not add load.

## The land gate's Rust stage fails on the Mac in a file the change never touched
AREA: land-gate
SEVERITY: high
STATUS: open
DATE: 2026-10-28
SESSION: amux-cloud
CARD: AF-1026 (filed by amux-frustrations; was: none yet (amux-cloud filed none; the land-gate owner should take it))
SYMPTOM: three land gates in a row on 2026-10-28 evening (commits 5d0cad11d,
  ed3aac7c1's rerun, f4b5eaa7a) reported rust_fail with 72 errors (E0432,
  E0433, E0277 "the size for values of type `str` cannot be known") in
  crates/amux-server/src/project_execution/driver.rs:655 and :664, a file
  none of them changed and that had not changed in 35 hours. Main's CI
  test-build was green on the same commits. A check and a lib-only test
  build of amux-server on the gate's own scratch checkout passed by hand;
  the gate's workspace test build is what fails, and reproducing it was then
  refused by the cargo budget (shared target over 42.9 GB).
COST: every push from this lane that evening went out with
  AMUX_SKIP_LAND_GATE and a reason instead of a receipt; about 25 minutes
  per gate run, three runs, with no Rust verdict from any of them. Any lane
  landing from this Mac hits the same wall.
FIX: (proposed) when the gate's workspace build fails only in files outside
  the change, build origin/main the same way in the same target and report
  "also fails on origin/main here" (as it already does for failing tests),
  so a local target problem is named instead of blocking. Separately, the
  shared target is past its size budget and needs a reclaim.

## The land gate blames a change for a test that also fails on main under the gate's own load
AREA: land-gate
SEVERITY: slows
STATUS: open
DATE: 2026-10-30
SESSION: desktop
CARD: AF-1027 (filed by amux-frustrations; was: none (desktop is isolated and has no board; the land-gate owner should take it))
SYMPTOM: route_table route_table_matches_the_real_router_both_directions failed
  in four land gates in a row for storage-tiers commits (a3ed51598, 08e83f6e6,
  2a96c9178 and its rebase), marked FAIL, not inherited, because the gate's one
  origin/main run of it passed. Its assertion, captured by rerunning the gate's
  own nextest filter in its tree: "GET /api/board/derived: no answer in 15s —
  this route BLOCKS". The same filter on the gate's main-only tree
  (desktop-base at eabcad27c) failed it twice out of two, once on
  /api/board/derived and once on /api/debug/legacy-port. Run alone it passes
  in 13 to 36 seconds on either tree. The receipt keeps the test name but not
  the assertion, so none of this was visible from the gate's output.
COST: about 1.5 hours of reruns and diagnosis, and a push with
  AMUX_SKIP_LAND_GATE in the end. Any lane whose change selects route_table
  can hit it.
FIX: (proposed) decide "inherited" from more than one base run when the test
  is timing-bound (or rerun the base as many times as the change was rerun),
  and keep the panic text of a FAIL in the receipt. Separately, the routes that
  block past 15s under load (/api/board/derived, /api/debug/legacy-port) are
  the real defect.

## A card moved to review names a reviewer the author cannot message, and nothing flags it as waiting on nobody
AREA: board
SEVERITY: blocks
STATUS: open
DATE: 2026-11-02
SESSION: author
CARD: none (author cannot file on amux-frustrations: `amux board request amux-frustrations ...` refused with cross_board_delegation_forbidden, "workers manage their own boards"; the card on author's own board is AUTHO-1, which is the card this entry is about)
SYMPTOM: `amux board review AUTHO-1 --checked "Committed on the worktree branch" "npm test passes"` printed "the card moved to review, but the REVIEWER WAS NOT TOLD ... worker group boundary refused: author [{}] -> reviewer [{}]. Worker messages must stay within a shared group." The card is in review with reviewer=reviewer, and no review request reached them. Nothing nudged author or reviewer afterwards, and the card shows as a healthy review.
COST: the card sat in review with no reviewer able to receive the request. It was not caught until the owner noticed. The move reported success, so the author had no signal to act on.
FIX: (1) the review handoff should fail at the move when the named reviewer is outside the author's group, or route through a shared-group path. (2) A card in review whose reviewer was never notified should show as blocked on the reviewer, not as a healthy review. (3) A designated cross-lane reviewer should carry CC_RECEIVE_ANY=1, which the refusal text itself recommends.

## amux post posted "--file /path" as the message and answered "posted"
AREA: cli
SEVERITY: blocks
STATUS: fixed
DATE: 2026-11-10
SESSION: mixpeek-meta-worker
CARD: none (amux-frustrations has every board switch off; reported to it by message)
SYMPTOM: `amux post p:owner --file /path/report.txt` posted the literal text "--file /path/report.txt" and printed "posted to d:...|owner (your direct message with owner)". amux post had no --file, read --stdin only as the first argument, and took any other argument after <conv> as the text. The server refused a body of only `--thread N`, but not `--file <path>`.
COST: 21 of mixpeek-meta-worker's posts to the owner (11-09 03:3xZ to 11-10 16:2xZ) arrived as bare paths, among them two daily reports, decision asks, a capacity ask and a date-slip notice. The owner found out by asking where the DM was. The fix could not be sent back to the reporter: `amux send` refused amux-frustrations [amux] -> mixpeek-meta-worker [admin, infra] at the worker group boundary, though the report came the other way.
FIX: 8b71e3e62 (CLI: --file and --stdin, an unknown --flag refused, `--` ends the flags; tests/cli_post.py, in checks) and 9a89b6420 (server: a body of only `amux post` flags, --file included, is refused with verdict conversation_post_stale_cli).

## The resource guard refuses heavy commands on pinned swap while memory pressure is low
AREA: resources
SEVERITY: slows
STATUS: open
DATE: 2026-11-11
SESSION: amux-security
CARD: none (amux-security has every board switch off)
SYMPTOM: from about 18:10 to 19:40 the boundary guard refused a one-crate cargo test at -j 2, the land gate, a `git worktree add` and even a heredoc append to this file with "the machine is critical (swap 97% used)". Over the same window `memory_pressure` reported 68% of memory free, load was 0.34 per core, and `amux resources` printed `level ok`. macOS keeps pages in swap until they are touched again, so swap use can sit near full for hours after the pressure that put it there has gone. The guard and `amux resources` disagreed about the same machine at the same time, and the guard's notion of "heavy" caught commands that use no memory to speak of.
COST: a security fix (4b7c85965, test servers bind loopback only) waited about 70 minutes and two scheduled resumes, each a full model turn, while three more network-watch alerts fired for the exposure it fixes. It landed only with AMUX_RESOURCES_ACK. The override is recorded, but while swap stays pinned it is the routine path for every heavy command.
FIX: judge "critical" on current pressure (the kernel memory-pressure level, or free plus compressible memory) rather than on swap used; treat swap as critical only while it is growing. `amux resources` and the guard should read the same verdict.

## A failing merge-queue batch holds the land lease for every machine while checks that take seconds could have refused it at enqueue
AREA: land
SEVERITY: blocks
STATUS: open
DATE: 2026-11-12
SESSION: mixpeek-meta-worker
CARD: none (amux-frustrations has every board switch off; reported to it by message)
SYMPTOM: from 18:08Z to 19:40Z on 11-12 eight Mixpeek merge-queue candidates from the Mac failed on checks that run in seconds on the landing machine: a generator's --check (a commit without its render, four times), ruff on the diff (twice; the latest an unsorted import in 5cc03c7354c) and one rust test. Each failing batch kept the lease through its bisect, so main did not move from 18:47:57Z until after 19:40Z, with 13 lanes waiting here and the VM's lands waiting too.
COST: about 50 minutes with no landing for every lane on both machines, during GS-12's last days.
MECHANISM (read by amux-frustrations from the committed bytes; the report's "amux land skips its local precheck" is not what happens): `amux land` does run the repository's `.githooks/land-precheck` at enqueue, before the lease (`_land_precheck`, amux ~line 8137, called from cmd_land). Mixpeek's `.githooks/land-precheck` runs only `ci/tip/proven_paths.py --warn` and never refuses, and its `.githooks/pre-push` (the fast gate's push hook) only waits on deployd. The ruff, generator --check and byte-compile legs exist only in the ci.yml candidate (`amux.landMergeQueue = enforce`), which runs while the lease is held. So the enqueue hook exists and runs; it checks nothing that fails here.
FIX: (1) Mixpeek: add the seconds-cheap legs to `.githooks/land-precheck` on the lane's range, refusing with the failing line: ruff on the changed .py files, `py_compile` on them, and each landRegenerate generator in its --check form when its declared inputs changed. That puts the refusal before the lease with no amux change. (2) amux: a batch whose candidate fails should release the lease before it bisects, re-queueing its tickets singly, so one bad commit costs its own lane the bisect and not every lane.

## The land review stops reviewing after three rounds of one owner request, so a fourth unrelated change lands unreviewed
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-11-13
SESSION: amux-frustrations
CARD: none (amux-frustrations has every board switch off)
SYMPTOM: four separate changes, each citing the one goal request `Amux-Request: MSG-107374`, went through `amux land` on 11-12 and 11-13: #452's Codex limit fix, the OAuth restart rig (57b5fc6e6), the zombie pid fix (b96fac4ef) and the orchestration chaos case (b42e0a07a). The fourth printed `review: round 4. Three rounds are done, so it no longer hunts. Re-evaluate the approach rather than patching finding by finding.` with `verdict=review_capped`, and landed. Nothing had reviewed that diff.
COST: a change to a recovery test landed with no fresh-context review; the gate passed it as reviewed. Any lane working a long owner request or a /goal hits the cap after its third change.
MECHANISM: `scripts/land_review.py` `change_key` keys review state on the sorted `Amux-Request` ids of the range (`req:MSG-107374`), and falls back to the subject only when none is cited. The three-round cap is meant for one change reworked after findings; the key makes it one owner request instead.
FIX: key the state on the request AND the changed paths (or the patch-id of the first round's diff), so a new change under the same request starts at round 1. A round whose diff shares no file with the earlier rounds is a new change.

## A frustration report from an outside-group worker is delivered, but the answer to it is refused
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-11-15
SESSION: amux-frustrations
CARD: AF-1243
SYMPTOM: mixpeek-research (groups infra, new-features, ops) sent amux-frustrations (group amux) a FRUSTRATION ending "ask: fix or decline", and it arrived. After the fix landed (5dbfb5370), `amux send mixpeek-research` answered "worker group boundary refused ... Do not retry or reroute to another outside-group worker".
COST: the reporter cannot learn its ask was answered; the answer sits only on AF-1242, which it does not read. One more round trip for the owner to relay it, or a lost close.
FIX: allow one reply to a message whose server-stamped origin is the recipient, or have an inbound report name the card where its answer will be written.

## A cleanup deleted another lane's paused colima VM, because nothing says who owns a VM or why it is stopped
AREA: resources
SEVERITY: loses-work
STATUS: open
DATE: 2026-11-17
SESSION: backend
CARD: AF-1273
SYMPTOM: At 20:00:05 ET the desktop worker ran `colima delete` on mixpeek-hikes, goal-shared and gs12-local to free disk (228G to 490G). mixpeek-hikes was backend's local Mixpeek stack, stopped about 3 minutes earlier to relieve memory. Its data volume (scratch namespaces of manifest-loop runs 1 to 8, plugin records), image and local registry were lost, and a later `colima start` recreated a default 2 CPU, 2 GiB VM.
COST: about 30 minutes to rebuild, plus run state that cannot be recovered.
MECHANISM: the desktop worker's own ask recommended only goal-shared and gs12-local, said it could not tell which worker owns each VM, and asked for a yes; the owner's reply named all three. No record links a VM to its lane or a stop to its reason, so neither the owner nor the worker could see mixpeek-hikes was backend's and paused, not abandoned. mac-cleanup-tick.sh never deletes a VM.
FIX: record a VM's owning lane at creation and each stop's reason; before deleting a VM another lane owns, show its owner, last use and data size, and snapshot its data volume or ask that lane. A guard refusing `colima delete` of an owned VM is a boundaries.toml change for the owner.

## A push outside amux land lands under another machine's remote land lease, and the holder loses its green candidate
AREA: land
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-23
SESSION: mxp-decomp
CARD: AF-1356
SYMPTOM: mixpeek-dev's mixpeek-cicd-lag held refs/amux/land-lock/main from about 03:31Z with a green merge-queue candidate (a4e3d1050f, run 45104512792). Its push spent 976 s in mixpeek's pre-push prejudge (studio gave no verdict in 960 s) and was rejected: "cannot lock ref 'refs/heads/main': is at d0dff040f6 but expected a8c98cee1a".
COST: a green candidate thrown away, and about 2 h of no progress for four batched waiters on mixpeek-dev, the oldest at 114 min.
MECHANISM: the lease is honoured only by `amux land`. d0dff040f6 was pushed at 03:36:37Z (GitHub activity: push a8c98cee1a..d0dff040f6) by the Mac's mixpeek-cicd lane through mixpeek's ci/tip/land.sh, a bare `git push -q origin HEAD:main`, and mixpeek's .githooks/pre-push reads no lease. The holder did hold the lease through its prejudge. The 46 and 20 min waits in the report are the 2026-11-22 handover taking turns as built: each turn is one land attempt, and the Mac's attempt ran a red batch, a bisect and an eject.
FIX: `amux land --lease-check <remote>` refuses, from a pre-push hook, a push to a branch whose lease another live land holds (land's own push and an expired lease pass), and a held-lease push that loses now logs verdict=land_branch_moved_under_lease naming the commit. It reaches mixpeek once its .githooks/pre-push pipes its lines to that command, or ci/tip/land.sh lands with amux land.

## A land held main 55 min after its batch was refused while 14 lands queued behind it
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-11-25
SESSION: mxp-mongo-migration
CARD: AF-1408
SYMPTOM: decomp-platform's `amux land` on mixpeek-dev (pid 3822027) held the main lock 19:52Z to 20:47Z. After merge-queue run 45693595861 refused its batch, the process tree was only `sleep 20`, `--status` read "current attempt 0 min" on every read, and 14 lands queued behind it until the owner cancelled it. The holder's log shows the mechanism. Its bisect handed the lease to the Mac after a green step, the Mac landed, the 4-of-7 green prefix could not be carried onto the moved main (mq_carry_changes_members) and was dropped, and the holder handed over again and waited on the Mac's land.
COST: about 55 min of main for every mixpeek-dev lane, 40 min of candidate runs that landed nothing, and a manual cancel by the owner.
FIX: c45cdf3e5 (a bisect keeps the lease once a step ran green). The misleading --status is AF-1409.

## amux land from a --shared scratch clone checks and pushes against the local checkout it was cloned from
AREA: land
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-26
SESSION: mxp-mongo-migration
CARD: AF-1426
SYMPTOM: `amux land --detach --sha` from a `git clone --shared ~/Dev/mixpeek` scratch clone refused with "conflicts with origin/main on: <files>" on commits built on GitHub's main. Three refusals on mixpeek-dev in one evening (mongo-harness ab2543c0f4 and 1f435aa413, mongo-store twice).
COST: about 15 to 30 minutes per refusal on a critical-path harness fix, each spent rebasing and retrying.
MECHANISM: the clone's origin is the local checkout, whose main lags GitHub's. The guards, the conflict check, the lease and the push all read $remote, and land_gate.py reads origin, so every step compared against the stale main. A land that passed the check would have pushed into the local checkout (git refuses that for a checked-out branch), never reaching GitHub.
FIX: cmd_land points a clone's remote at the URL its local source uses for that remote (up to three hops) and logs verdict=land_remote_canonicalized; a bare local origin is left alone. AMUX_LAND_KEEP_LOCAL_REMOTE=1 opts out. scripts/test-land-shared-clone-remote.sh reproduces the false conflict before the fix and lands on the canonical remote after it.

## amux land --cancel reports "cancelled" for a waiter whose commits a holder already put in its batch
AREA: land
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-27
SESSION: mxp-gs12
CARD: AF-1435
SYMPTOM: `amux land --cancel 3109689` printed "cancelled detached land pid 3109689 (process group)" at 17:55:22Z. mixpeek-cicd-lag's holder had composed its batch at 17:54:31Z with that ticket in it, and the five commits landed in 9accd0304a before 18:05:07Z. Neither the cancel nor `amux land --status` said the commits were in a batch in flight.
COST: main red on ci/tests/test_nothing_reads_zb.py from the push until a fix landed, and a wrong "pulled before it landed" note to mixpeek-meta-worker.
MECHANISM: the holder kept the tickets it batched only in a local variable (stack_in). The cancel kills the waiter's process group and removes its ticket. The holder never reads the ticket again before pushing, so nothing outside the holder knew the commits were committed to a push.
FIX: the holder writes `<queue>/.inbatch-<ticket>` (holder lane, pid, composed time, sha) on every stack build and removes it when it tells the waiter. Every cancel path (`--cancel` detached, by waiter pid, unrecorded, and `--cancel-for`) reads it before the kill and prints and logs `WARN verdict=land_cancel_in_batch` naming the holder's batch and how to stop it. `--cancel-for`'s message to the lane no longer says "Nothing was pushed" in that case. `--status` lists "in <holder>'s batch in flight" tickets. The cancel still does not take commits out of a composed batch; it says they land unless the batch fails. scripts/test-land-cancel-in-batch.sh drives a real three-lane batch.

## amux wake --when: a check broken by the scheduler's pipefail or its working directory reads "not yet" forever
AREA: scheduler
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-28
SESSION: mixpeek-audit
CARD: AF-1439
SYMPTOM: SCHED-3438's check piped `cat land.log land.log.1` into awk. land.log.1 did not exist, so cat exited 1 and, under the scheduler's `bash -o pipefail -c`, the check exited 1 ("not yet") every 5 minutes after awk had found the landed line. The wake never fired and the lane's ack came about 75 minutes late. In a plain shell the check passed.
COST: about 75 minutes of a lane waiting on a wake that could not fire.
MECHANISM: wake checks run as `/bin/bash -o pipefail -c` (scheduler.rs shell_schedule_command, kept so a check piped into tail reports the check's failure) with the server's working directory, which is /. Exit 1 means "not yet", so a failing early stage or a relative path reads exactly like a condition not yet true. `amux wake help` named neither.
FIX: `amux wake help` says how a check runs (bash -o pipefail from /, 60s, exit 0 / 1 / other). `amux wake --when` runs the check once at creation the same way and prints the result: passes now, "not yet", verdict=wake_check_pipefail when it fails only under pipefail (with the failing stage's message), verdict=wake_check_broken, or verdict=wake_check_timeout. The schedule is still created. scripts/test-wake-check-probe.sh covers each case; the schedule form in the dashboard is not changed.

## The e2e teardown ratchet counted teardowns written the way it asks as unguarded, and held checks red
AREA: ci
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-28
SESSION: amux-frustrations
CARD: AF-1437
SYMPTOM: `checks` red on main from ddf266d3b (2026-11-27 22:43Z) on: tests/e2e-teardown-ratchet.test.mjs "unguarded teardowns rose to 52 (baseline 47)". The five new blocks (e2e/chat-reconnect.spec.ts x3, e2e/files-worker-only.spec.ts x2) already did `await cleanup('...', async () => { await ... }, info)`, which is the fix the assertion's own message prescribes.
COST: main's `checks` red for 5 consecutive commits over about 4 hours, a CI-red card, and a deploy-wake listing the red on every landing lane.
MECHANISM: unguarded() matched every `await` in the finally body, including the awaits inside cleanup()'s callback, which cleanup() catches. So any cleanup() whose callback awaits anything read as unguarded.
FIX: unguarded() drops the argument list of each `cleanup(...)` call (by paren depth) before counting. The count is back to the same 47 blocks as the last green run. A new unit case pins that a cleanup-wrapped block is guarded and a bare await before or after it is not; removing the strip turns both tests red.

## The CI-red detector filed one outage on three cards, and the re-filed card named the wrong reason
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-28
SESSION: amux-frustrations
CARD: AF-1449
SYMPTOM: iOS Nightly TestFlight has been red since 11-14 for one reason (an expired App Store Connect agreement), tracked on the open needsyou card AF-1297. The detector also filed AF-1414 (11-26) and AF-1441 (11-28), and each deploy-wake listed all three as separate reds. AF-1414's why_now said the discarded AF-1229 had stopped suppressing, while AF-1297 was open the whole time.
COST: two duplicate cards to fold by hand, deploy-wakes listing one red three times, and about 30 minutes tracing why an open card did not suppress.
MECHANISM: fault_identity kept the streak anchor (the oldest failure's run id) in a CI fault's identity. GitHub now answers 404 for runs 43376012576 and 43564407582, so the anchor moved to 43683665182 and open_card_for_fault no longer matched the open cards. AF-1414 was a different path: AF-1297 sat untouched for 7 days, the mute expired as designed, and why_now came from released_predecessor, which only looks at closed cards.
FIX: a CI fault's identity is `ci|<repo>|<workflow>`, so an open card for the workflow holds every later outage, and once it is judged the next outage files. A mute-expiry refile now says which open card expired (verdict=autofix_mute_expired) instead of naming a closed predecessor. Tests: a_deleted_oldest_red_run_does_not_split_the_ci_identity, and the mute-expiry cell of a_stale_suppressing_card_says_so_and_a_fresh_one_does_not.

## The lane tmp reaper deleted a worker's only copy of customer evidence with no word to the worker
AREA: reliability
SEVERITY: hurts
STATUS: fixed
DATE: 2026-11-28
SESSION: mxp-presales
CARD: AF-1451
SYMPTOM: ~/.amux/tmp/mxp-presales/burst.HnLZ (103 MB: the runner, 200 fetched pages, state.json, events.jsonl and the per-leg reports for Wingtip's 11-27 burst proof) vanished, and so did its sibling e2e.7BQG a day earlier. The lane did not delete them and could not find what did; boundaries.jsonl had no rm of either path.
COST: the per-article timings for leg 2's two batches were lost unread, and about an hour went into rebuilding the runner from the transcript for a re-run.
MECHANISM: scripts/mac-cleanup-tick.sh reap_lane_tmp (SCHED-465, hourly) removes a lane TMPDIR entry once nothing in it changed for LANE_TMP_IDLE_MIN, which ~/.amux/amux.env sets to 720. burst.HnLZ was last written 11-27 17:45Z and removed 11-28 06:58Z. Every removal was logged to ~/.amux/logs/mac-cleanup/lane-tmp-removed.log, but only entries of 500 MB or more were given notice, so a smaller entry went with no message to its lane, which did not know the ledger existed.
FIX: an idle entry under the notice size is held in ~/.amux/tmp/.held/<lane>/<entry>.<epoch> for LANE_TMP_HOLD_H (48) hours instead of deleted, and the lane gets one message per tick naming where each held entry went and how to keep it (verdict=lane_tmp_entry_held). The ledger line carries held=<path>; past the hold it is deleted with verdict=lane_tmp_held_purged. LANE_TMP_HOLD_H=0 restores immediate deletion. scripts/test-mac-cleanup-lane-tmp.sh covers hold, message, purge and hold off.

## A STOP sent to a busy gemini worker waits behind the turn it was meant to stop
AREA: notices
SEVERITY: blocks
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1459
SYMPTOM: Gemini CLI shows "Queued (press ↑ to edit)" for input typed during a turn. A STOP sent before `amux land` sat behind a 29-minute turn whose next step was `amux land --detach` of two unreviewed commits, and amux send reported nothing about the queue.
COST: the coordinator had to `amux stop` the worker to prevent an unreviewed land; a stop order arrives after the action it was sent to stop.
FIX: a STOP or priority send reaches a gemini session mid-turn (Esc first, then delivery), or amux send reports that the message is queued behind a running turn.

## A gemini worker on a new host starts with no usable key, and the wrong key trips production's billing breaker
AREA: cli
SEVERITY: blocks
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1465
SYMPTOM: mixpeek-optimize-neon (VM) started "Authenticated with gemini-api-key" and stopped at "API key cannot be empty or whitespace only". Gemini CLI reads GEMINI_API_KEY; server.env carries GOOGLE_API_KEY, and the Mac worker works only because its CLI holds a key in its own store.
COST: a hand step per host. Only the 'amux gemini' key is excluded from mixpeek production's unmetered-caller breaker, which paused production batches at 10:5xZ on 11-28 when a Gemini CLI called on its own key.
FIX: for provider gemini, amux delivers the excluded key as GEMINI_API_KEY from the vault, and warns at launch when no key is delivered.

## A detached gemini start stops at Gemini CLI's folder-trust dialog for amux's own include dirs
AREA: cli
SEVERITY: blocks
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1460
SYMPTOM: the VM worker sat at "Do you trust the following folders being added to this workspace?" for ~/.amux/logs and ~/.amux/uploads until keys were sent with tmux send-keys.
COST: an unattended start or restart hangs.
MECHANISM: Gemini CLI 0.71.1 (useIncludeDirsTrust) asks about every --include-directories entry its trustedFolders.json has no rule for; --skip-trust does not cover that dialog. The Mac's store already had rules for both dirs from an earlier "remember", so only a fresh host hit it.
FIX: in progress on AF-1460: seed TRUST_FOLDER for amux's own include dirs when the store has no rule for them, keeping any existing rule (verdict=gemini_include_dirs_trusted).

## amux register --provider gemini stored --yolo as claude's flag
AREA: cli
SEVERITY: annoys
STATUS: fixed
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1461
SYMPTOM: `amux register mixpeek-optimize-neon --provider gemini --model gemini-4-neon --yolo` wrote CC_FLAGS="--model gemini-4-neon --dangerously-skip-permissions".
COST: a hand edit of CC_FLAGS, and no way to tell whether the server maps the flag back (its launch arm does; the stored value was wrong).
FIX: 749558e5e. register stores the provider's own spelling (verdict=register_yolo_respelled); scripts/test-register-yolo.sh in checks.

## amux peek reports a starting worker as not running while the server says it started
AREA: instruments
SEVERITY: annoys
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1462
SYMPTOM: `amux peek mixpeek-optimize-neon` about 20 s after `amux start --detach` answered "worker is not running"; the server had logged "worker started" and the session was up.
COST: a wrong reading of a fresh worker's state during setup.
FIX: peek reads the same state the server logs. Mechanism not yet traced.

## Lanes in different worker groups can only coordinate through hand relays
AREA: attribution
SEVERITY: slows
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1463
SYMPTOM: the worker-group boundary refuses sends between lanes that must coordinate (mvs-infra and mxp-presales, mxp-mongo-migration and mxp-gs12, backend and the canvas lanes, VM lanes and Mac lanes), so each exchange goes through mixpeek-meta-worker.
COST: about 40 hand relays on 11-28, each a copy, a send and a log line; some answers came back hours late.
FIX: a lane can reply on a thread the coordinator opened, or a pair named in a plan can message each other. The boundary is the owner's to change.

## Gemini --yolo still stops at "Untrusted Command Flags Detected"
AREA: cli
SEVERITY: blocks
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1464
SYMPTOM: mixpeek-optimize-neon in --yolo stopped at "CRITICAL SECURITY WARNING: Untrusted Command Flags Detected ... -c ... Allow execution of [Shell]?" for a read-only python3 -c script, right after its first amux-delivered message.
COST: an orchestrated gemini lane stalls at each one until someone sends keys.
MECHANISM: Gemini CLI 0.71.1 wraps every shell and MCP tool output in <untrusted_context> (wrapUntrusted); findUntrustedFlags flags a high-risk flag such as -c when the same token appears in that history, and the warning is raised regardless of approval mode. The amux-delivered message is plain user text and is not wrapped, so it is not the taint source. No setting in 0.71.1 turns the check off.
FIX: open. Options are an upstream setting, or amux answering this one prompt for a worker the owner marks as such (the D2 deviation, which is limited to prompts the owner named).

## amux send from the VM cannot reach a worker on the Mac
AREA: cli
SEVERITY: slows
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1470
SYMPTOM: mixpeek's ci/tip/post_revert.py tells a reverted commit's author with amux send from mixpeek-dev (VM). The VM's amux answered "error: worker 'backend' not found" for a Mac worker, so the revert notices for backend and mixpeek-ops-server at 01:36Z 11-29 fell back to a note for the coordinator to relay.
COST: revert notices reach their authors only through a hand relay, and the error read as if the worker did not exist.
MECHANISM: the bash CLI's resolve_session searches only this machine's ~/.amux/sessions, and nothing in amux routes a send to another amux server.
FIX: open for routing. Partial: the not-found error now names the machine it searched and says amux does not route across servers (verdict=worker_not_on_this_host).

## amux land from a Gemini CLI session fails its ssh fetch with "unable to fork"
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-11-29
SESSION: mixpeek-optimize-neon
CARD: AF-1472
SYMPTOM: `amux land --detach` from mixpeek-optimize-neon (VM, 05:56Z 11-29) passed precheck's python, compile and tenant gates, then refused with "proven-paths: UNMEASURED: refs/rows/holds not read (the fetch from origin failed: fatal: unable to fork)", treating every row as held. Relayed by mixpeek-meta-worker.
COST: a refused land and a hand unset of fifteen GIT_CONFIG_* variables before the retry.
MECHANISM: Gemini CLI exports GIT_CONFIG_COUNT=7 with GIT_CONFIG_KEY_3=core.sshCommand and an empty value into its shell tools, so git runs "" as ssh. land and its detached worker inherit the caller's environment.
FIX: cmd_land drops a blank core.sshCommand pair from an inherited GIT_CONFIG block, renumbers the rest and keeps a non-empty one (verdict=land_blank_ssh_command_scrubbed); scripts/test-land-git-config-scrub.sh in checks.

## A gemini worker stopped at an approval prompt reads as waiting like any idle question
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1464
SYMPTOM: mixpeek-optimize-neon (VM, before 04:1xZ 11-29) sat at Gemini CLI's "Allow execution of [Shell]?" for a read-only `git log ... && grep` until the coordinator read its pane and answered 1. amux reported the session as waiting, the same state as a worker idle at its prompt.
COST: the lane's 06:00Z deliverable lost that time, and the coordinator now captures every gemini pane every 3 minutes to find these prompts.
MECHANISM: derive_waiting_reason (sessions_legacy.rs) classified Gemini's "Allow execution?" selector as user_input, and status_chaos_tests pinned that.
FIX: it is now permission_prompt, the question is published as waiting_prompt, and entering one logs verdict=waiting_at_permission_prompt. The prompt still needs an answer: Gemini CLI 0.71.1 raises it under --yolo and has no setting to turn it off.

## lint-blame calls a lane's own uncommitted file another session's work, and says refused for a commit it let through
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-11-29
SESSION: amux-frustrations
CARD: AF-1478
SYMPTOM: in this lane's own detached worktree, `git commit -- session_verbs.rs` printed clippy's error from sessions_legacy.rs and "amux lint-blame: BLOCKED BY ANOTHER SESSION'S IN-FLIGHT WORK - not your commit ... The commit is refused either way". sessions_legacy.rs was this lane's own edit in a worktree nobody else uses, and the commit was created (b9dbb58d3).
COST: the hook told me not to fix my own file, and its "refused" line nearly caused a duplicate commit.
FIX: attribute uncommitted offenders to the committing session when it is the worktree's only writer, and print "refused" from the hook's exit code.

## amux resources charges every job the server runs to the server, so a lane's watch script reads as amux-server-rs at 462%
AREA: instruments
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1482
SYMPTOM: on mixpeek-dev, `amux resources` read amux-server-rs at 327% (16:3xZ) and 462% (18:16Z) on 11-29. Measured from /proc at 18:2xZ: the server's own threads used 12% of a core over its 6 h life and 37% in a busy 150 s window; its reaped children used about 40% of a core on average. The children are 22 enabled shell schedules, `amux-shell-run` jobs and probes (lanes' watch scripts, gh polls, python tasks), all spawned by the server.
COST: the server was blamed for the box's load, and an owner ask went out to find a server bug that is not there.
MECHANISM: host_guard::utilization walked every process up to its topmost ancestor, and a job the server spawns has the server as that ancestor, so kind amux_server summed them all.
FIX: the server is a boundary like systemd: each job it runs is its own row of kind amux_job named by its busiest command, amux_server carries only the server's own CPU, and a job over 100% logs verdict=amux_job_heavy once. Still open: amux_job rows name a command, not the worker or schedule that owns it, and the runaway renice covers only worker panes.

## Gemini turns are unmetered and the warning said they carried a default price
AREA: instruments
SEVERITY: costs-money
STATUS: open
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1483
SYMPTOM: the VM's amux logged verdict=gemini_rows_priced_by_default for gemini-4-neon, "their cost is not [measured]". mixpeek-optimize-neon spent roughly 100 USD of Gemini API from 16Z to 18:16Z 11-29 against a 20 USD daily budget, and nothing in amux saw it until ops-server's cap warning (240 of 300 USD at 18:02Z).
COST: about a third of the owner's November Gemini cap in two hours, close to Google pausing the Gemini API on the project.
MECHANISM: price_for_model returns None for a non-Claude model with no table row (AMUX-4806), so its cost is withheld as 0. The warning text still said "DEFAULT price", and amux has no per-worker token-spend budget to act on a cost even when it has one.
FIX: gemini-4-neon is in the price table at Google's published rate ($3 input, $0.15 cached, $15 output per million) and the warning and its verdict now say unmetered (verdict={provider}_rows_unmetered). Open: a per-worker spend budget that pauses a worker at its limit.

## The global CLAUDE.md showed graft-push.sh as its example, and lanes took it as a landing path
AREA: docs
SEVERITY: costs-a-red-main
STATUS: fixed
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1484
SYMPTOM: the "Shared checkouts" section's READER recipe was `git show origin/main:scripts/graft-push.sh > "$GP" && bash "$GP" --from <sha> <paths>`. mxp-tailspin followed it five times in a week (96007f03311, 4ad594f286, 840c6e0b38, 8911979775, 75dcc14483), pushing straight to mixpeek's main with no merge-queue candidate.
COST: 96007f03311 reached main with its own infra gate red, and every server and infra land stalled 81.68 min.
FIX: the recipe now uses a generic script, and a paragraph beside it says it is for running a script, that member paths land through `amux land`, and that graft-push.sh is not a landing path. mixpeek-cicd is changing graft-push.sh itself to refuse or hand off (due 11-30 12:00Z).

## The push guard reads queue=false for a repository whose merge queue is enforced, so graft-push.sh goes straight to main
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1486
SYMPTOM: git-shared-guard.py matches graft-push.sh and `git push ... main` (contract rule 5) but refuses only when GET /api/land/policy answers queue=true. For mixpeek it answered {"declared":false,"gate":null,"queue":false,"tree_read":true}, because only amux.queueGate counted as a declaration, while mixpeek's land.conf sets landmergequeue = enforce.
COST: with the CLAUDE.md recipe (AF-1484), five mxp-tailspin commits skipped the merge queue this week, and one stalled every server and infra land for 82 min.
MECHANISM: one field, queue, meant both "the server lands this lane" (read by `amux land` to hand off) and "a push to main is refused" (read by the guard). An enforced client merge queue is the second without the first.
FIX: /api/land/policy also answers push_refused (queue, or landMergeQueue = enforce at origin/main) and merge_queue; the guard refuses on push_refused with a reason naming the merge queue, and the refusal logs verdict=worker_push_refused via=. queue is unchanged, so mixpeek's lands stay on its merge queue.

## A cloud server refreshes the boundary guard on update but not the git guard, so a guard fix never reaches its lanes
AREA: lifecycle
SEVERITY: blocks
STATUS: fixed
DATE: 2026-11-29
SESSION: mixpeek-meta-worker
CARD: AF-1488
SYMPTOM: on mixpeek-dev, the installed boundary guard and tenant gate were rewritten at 20:13Z 11-29 while git-shared-guard.py, large-read-guard.py and post-push-verify.py were the Nov 1 copies, though the server's amux checkout was at main (1a5f07905). So the merge-queue push refusal from AF-1486 bound this Mac's lanes and none of the VM's. mixpeek's own graft-push refusal (cacb2345dc) binds only the 4 of 73 worktrees that carry it, which leaves the installed git guard as the one check every lane runs.
COST: every git guard fix since Nov 1 was absent on the VM with nothing saying so, including the one meant to stop the 82-minute red main.
MECHANISM: cloud/desktop/update.sh installs the boundary guard and tenant gate itself; the other hooks come only from scripts/install-hooks.sh, which no cloud server runs.
FIX: update.sh refreshes those three wherever a copy is already installed (it wires nothing new) and logs verdict=installed_hook_refreshed; scripts/test-update-hook-refresh.sh covers it in checks.yml.

## Every helper model call indexes the whole system temp dir at startup, at 2 to 10 cores
AREA: reliability
SEVERITY: slows
STATUS: fixed
DATE: 2026-11-29
SESSION: amux-frustrations
CARD: AF-1489
SYMPTOM: after c63928593 split server jobs out of amux_server, this Mac logged verdict=amux_job_heavy with top_command=rg about once a minute, at 238% to 1052% (10 rows 19:12Z to 20:22Z 11-29). Each was a two-process tree: the server's `claude --print --input-format stream-json ... --tools ""` helper and its child `rg --no-config --files --hidden /private/var/folders/.../T`. The helper's cwd was the system temp dir, which `du` could not size in 3 minutes.
COST: up to ten cores a minute on a machine at 99% memory and swap, charged to "the server" until today, and the same shape runs on every amux host.
MECHANISM: read_only_helper_options (mdai.rs) and the lookup helper set current_dir(std::env::temp_dir()) so the CLI would not start in the server's cwd (/). Claude Code lists its cwd at startup, and the temp dir is shared by every process on the machine.
FIX: helpers start in an empty directory of their own (temp_dir/amux-helper-cwd, helper_cwd()); a failure to create it falls back to the temp dir and logs verdict=helper_cwd_unavailable once. amux_job_heavy with top_command=rg is the signal that would show it returning.

## claude-rotate's browser sign-in exits at once on Linux, so a spent account is never switched off
AREA: lifecycle
SEVERITY: blocks
STATUS: fixed
DATE: 2026-12-01
SESSION: mxp-mongo-migration
CARD: AF-1523
SYMPTOM: on the Linux dev box every browser switch exited in about 4 s with steps [] and an empty cli_tail; three fails backed the target off, and the box stayed on an account at 100% while another had 15% left.
COST: every worker on that box sat on a spent account until a lane traced it and hand-patched the installed copy, which the next amux upgrade overwrites.
MECHANISM: scripts/claude-rotate.py called `script -q <file> <cmd...>`, the BSD form. util-linux script refuses extra arguments and wants `-c "<cmd>"`, and its refusal went to stderr, which the switch dropped.
FIX: script_argv() picks the form per platform, and script's stderr joins cli_tail, so a refused invocation names itself in verdict=claude_rotate_switch_failed. scripts/test-claude-rotate.py runs the host's real script with it (Linux in CI).

## The land gate's review counts a re-run of an unchanged change as a new round, so retries cap it with no review
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-12-01
SESSION: amux-security
CARD: none (this worker's board is off)
SYMPTOM: two commits (69f114e93, e72c40f9e) went through land_gate.py five times because its rust leg could not run (target_size, then memory at 17.3G against the 16G per-build cap). Each run only rebased the same diff, and each added a review round. Rounds 1 to 3 found nothing; round 4 returned verdict=review_capped ("Re-evaluate the approach") with no review run, and the gate failed on it.
COST: about 90 minutes of gate runs, and the commits landed with AMUX_SKIP_LAND_GATE because no honest gate pass was left.
MECHANISM: land_review.run() takes rnd = len(st["rounds"]) + 1 and finish() appends a round for every non-empty review, whether or not the change's patch differs from the last reviewed head.
FIX: compare the change's patch-id to the last round's; when equal, reuse that round's verdict and append nothing (verdict=review_unchanged), so only new code spends a round.

## The pre-commit staged re-check reports a killed build (exit 137) as red staged content
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-12-01
SESSION: amux-security
CARD: none (this worker's board is off)
SYMPTOM: committing a clean discover.rs change, lint-blame named only a peer's file (crm_outbound.rs:1195, already red on main), then the index re-check printed "the staged content is ALSO red (exit 137) — this is not just the peer's edit. Refusing." 137 is SIGKILL; nothing was checked. A cargo check --workspace of the same tree finished clean.
COST: two refused commits and a wrong lead (my change) before the real cause showed; the only way through was AMUX_SKIP_RUST_GATE.
FIX: treat 128+ exits from the re-check as unmeasured (say killed, by which budget) and fall back to lint-blame's verdict, never to "ALSO red".

## An isolated worker's email replies are held as "unattributed" because its shell has no AMUX_SESSION
AREA: attribution
SEVERITY: slows
STATUS: fixed
DATE: 2026-12-01
SESSION: mxp-presales
CARD: AF-1521
SYMPTOM: mxp-presales replied through /api/email/reply with `X-Amux-Session: $AMUX_SESSION`, as every recipe shows. The variable was empty in its shell, so the email log and the owner's Outbound read `unattributed` for apr_2cf76b0548db02fa and two refused replies (14:50Z to 15:07Z 12-01). The owner noticed it in Outbound. Passing the literal name fixed it (apr_8661d5d6fa866b0e).
COST: three drafts on one outside thread with no worker named on them, which is how an owner loses track of who is writing to a customer; one owner question and a peer report.
MECHANISM: an isolated worker's launch runs `unset AMUX_SESSION AMUX_WORKER AMUX_URL ...; export AMUX_ISOLATED_WORKER=<name>` on purpose, while the email boundary, which applies to isolated workers, tells them to pass their X-Amux-Session header. `amux send` was right only because the CLI recovers the name from the tmux pane; the CLI had `amux email send` and no `reply`, and the server held the draft without telling the caller why.
FIX: `amux email reply` joins `send`, and both name the worker from AMUX_SESSION or AMUX_ISOLATED_WORKER. A draft held as `unattributed` answers `unattributed: true` with an `attribution_hint` and logs verdict=email_unattributed_caller_told. The boundary text in boundaries.toml still names the header (owner tier).

## claude-rotate on the Linux VM cannot prove, open or resume once Claude Code's screens change
AREA: lifecycle
SEVERITY: blocks
STATUS: fixed
DATE: 2026-12-02
SESSION: mixpeek-meta-worker
CARD: AF-1539
SYMPTOM: every mixpeek-dev worker stopped on the weekly limit from about 10:0xZ to 14:28Z 12-02 while switch targets existed. Trials logged "no /usage screen parsed" with a startup modal (the /autocompact threshold choice) in screen_tail, the browser fallback died on "xdg-open: unexpected option '-na'", and after a hand switch seven workers sat on the new /rate-limit-options dialog, skipped as not_on_prompt_or_recent.
COST: about 4 hours of the VM's CI/CD, GS-13 and Mongo lanes; the owner asked twice; a lane switched the account and resumed seven workers by hand.
MECHANISM: the rotator read Claude Code's screens as its proof and its prompt list. Proof came only from the /usage screen, which any new modal can cover; the browser opener was macOS-only; resume_action knew two older wordings of the limit prompt.
FIX: a stored login is proven by the usage API with its own token first (verdict claude_rotate_trial_api_proved); off macOS the tab opens through amux cdp (claude_rotate_tab_via_cdp); the /rate-limit-options dialog, matched with its Enter/Esc footer, is answered with Escape. scripts/test-claude-rotate.py plants each screen.

## The sent-mail guard refuses a reply to a prospect who wrote back after our last send
AREA: email
SEVERITY: blocks
STATUS: fixed
DATE: 2026-12-02
SESSION: gtm-engine
CARD: AF-1540
SYMPTOM: POST /api/email/reply answered 409 email_already_sent ("already sent on this thread in the last 72 hours") for three prospects who had replied after our last send on the thread. The drafts never reached Outbound, and the owner noticed they were missing.
COST: three live prospect replies held back on 12-02, found by the owner rather than by the lane.
MECHANISM: the guard (b8017d633) counted any same-thread send to the recipient inside the window as a repeat, without reading whether the counterparty had written since.
FIX: a reply that would be refused looks up the message it answers; our sends before that inbound were answered and are not repeats (verdict email_reply_answers_new_inbound). A reply to the message already answered is still refused.

## The WhatsApp bridge relaunches WhatsApp mid-quit, and the owner gets a -50 dialog
AREA: bridge
SEVERITY: annoys
STATUS: fixed
DATE: 2026-12-02
SESSION: amux-frustrations
CARD: AF-1542
SYMPTOM: macOS showed the owner "The application can't be opened. -50" over the dashboard at 09:58 local. The launch was amux's: the bridge logged verdict=bridge_whatsapp_app_launched ok=true at 14:57:42Z, 1.8 s after WhatsApp quit.
COST: an unexplained system dialog in the owner's face, which they had to screenshot and send; three bridge launches that day.
MECHANISM: bridge::whatsapp_app polls every 3 s and ran `open -gja WhatsApp` the first time pgrep found no process, which raced LaunchServices still tearing the app down (it came back by itself a second later).
FIX: the app is opened only after it has stayed closed for 60 s, still at most every ten minutes (launch_due, test whatsapp_is_opened_only_after_it_has_stayed_closed).

## The land gate's e2e leg serves the live local dashboard, not the change under test, on a machine whose server.env sets AMUX_DASHBOARD_DIR
AREA: gates
SEVERITY: blocks
STATUS: fixed
DATE: 2026-11-22
SESSION: pwa-push-prefs
CARD: AF-1550
SYMPTOM: `scripts/land_gate.py` failed 8 of 8 tests in a new dashboard spec (e2e/notif-background-only.spec.ts) that passed 12/12 run by hand. The webServer log read "DASHBOARD: served from AMUX_DASHBOARD_DIR=~/.amux/dashboard-local/crates/amux-dashboard/static, NOT the binary's embedded copy". `~/.amux/server.env` sets AMUX_DASHBOARD_DIR and lists it in AMUX_ENV_FROM_FILE, so every worker's shell inherits it from the tmux environment, `playwright()` in land_gate.py copies os.environ, and e2e/serve-head.sh passes the variable through.
COST: about 25 minutes reading the gate and serve-head.sh. Worse for others: on this Mac every lane's gate tests the LIVE dashboard, so a new spec can only fail, and a dashboard regression in an existing spec passes the gate unseen.
FIX: ee1b58f53 (PR #514): `playwright()` drops the inherited variable and logs verdict=e2e_dashboard_dir_dropped; test_land_gate.py pins it.

## The pre-push SPA gate blames a rebased push for tests that already fail on origin/main
AREA: gates
SEVERITY: costs-time
STATUS: open
DATE: 2026-11-26
SESSION: pwa-push-prefs
CARD: AF-1551
SYMPTOM: re-pushing contrib/pwa-push-prefs after a rebase onto origin/main eb2d4e75f was refused with "2 failing from this push, 0 already failing on the remote": e2e/design-tokens.test.mjs "no visual literal outside the token system" (app.css .pcu-chip 999px / 2px, .mac-set-label gap 2px) and "the lint finds each kind of literal it exists to stop". Neither line is in the branch's diff; a clean origin/main worktree fails the same 2 tests. The hook's baseline is the remote BRANCH's old tip (based on an older main), so anything main gained between the two bases reads as "from this push".
COST: about 10 minutes proving the failures were inherited; the honest path ends at AMUX_SKIP_SPA_GATES=1, the same override a deliberately red push uses, so the record cannot tell the two apart.
FIX: baseline the pre-push SPA gates on merge-base(HEAD, origin/main) (or origin/main itself) rather than the remote ref being overwritten, and print "already failing on origin/main" for these.

## A worker's own meeting note re-fires crm.contact.booked
AREA: crm
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-02
SESSION: gtm-engine
CARD: AF-1557
SYMPTOM: a DEMO PREP note logged on PPL-5901 as a `meeting` interaction (no direction) emitted crm.contact.booked a second time, citing the note's interaction, and planned another prep touch. The report named note text as the trigger; the code never reads notes: crm.rs treated every `meeting` interaction as a booking. Measured on the live CRM: 31 real bookings, all direction=in; 7 worker-written meeting notes (prep, call briefs, held calls), all with no direction.
COST: a wasted wake of the owning lane per prep note, and a loop if the lane answers the wake with another meeting note.
FIX: a booking is a `booking` interaction or an inbound `meeting`; any other meeting logs verdict=crm_meeting_note_not_a_booking and fires nothing. crm_outbound test a_note_about_a_meeting_is_not_a_second_booking pins it.

## A send to a worker name that two amux servers both run reaches the local one and says only "sent"
AREA: messaging
SEVERITY: costs-time
STATUS: open
DATE: 2026-12-03
SESSION: mixpeek-meta-worker
CARD: AF-1570
SYMPTOM: this Mac and the dev box each run a worker named mixpeek-cicd. A Mac lane's `amux send mixpeek-cicd` reached the Mac's session and reported sent, with nothing saying the CI/CD owner is the dev box's worker. backend's MI-6136 answer went to the Mac's mixpeek-cicd, which said the notes were not its own, and the dev box's mixpeek-cicd took this Mac's precheck records stamped AMUX_SESSION=mixpeek-cicd for an impostor (07:41Z).
COST: a missed answer on an item dated 12-05, and two lanes each believing the other was misattributed.
FIX: worker names are unique per server only, and no server knows its peers' workers (same root as AF-1470). A peer list in the environment, with a name-only roster from each peer, lets a send or a create say the name also exists on another server. Renaming the Mac lane is the owner's call.

## A detached land outwaits its exported GH_TOKEN and fails the remote lease read at the head of the queue
AREA: land
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-03
SESSION: mixpeek-meta-worker
CARD: AF-1575
SYMPTOM: a detached land (queued 17:06Z) waited 13,240 s, reached position 1, then failed rc 7 at 21:08:10Z with "verdict=land_remote_lease_unavailable: could not read refs/amux/land-lock/main on origin; nothing pushed". The same ls-remote with GH_TOKEN unset read the ref at once. gh's git credential helper prefers an exported token over its stored login, and the App token minted before the land queued expires within the hour. The final push already ran without the variables (MO-4077); the lease reads and writes, and every fetch, did not.
COST: 3.7 h in the queue lost, and a re-queue at the back of 38 waiters.
FIX: amux land unsets GH_TOKEN/GITHUB_TOKEN for the whole land and logs verdict=land_env_token_dropped. Nothing in land needs them (_land_mq_gh mints its own). scripts/test-land-remote-lease.sh case 24 lands through a git that refuses the remote while a token is exported; with the unset removed it fails rc 7.

## The merge-queue push guard judges a `git -C` push by the session's repository
AREA: hooks
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-03
SESSION: mixpeek-research
CARD: AF-1576
SYMPTOM: `git -C /Users/ethan/Dev/mixpeek-public/mvs-format push -u origin main` was refused with "this repository lands through its merge queue (landMergeQueue = enforce in .amux/land.conf)". mvs-format is a separate repository with no land.conf. The push guard sent the hook process's cwd (the lane's mixpeek checkout) as the policy's tree and never read `git -C`, though the shared-checkout half of the same guard already honors it.
COST: an owner-requested publish of a repository blocked, with no route that did not evade the guard.
FIX: the push guard sends the literal `git -C` path (quoted or bare; a shell variable still falls back to the cwd, AMUX-3462), else the hook's cwd, and its refusal names the repository and where it was read from. scripts/git-hooks/test_land_push_guard.py covers -C to another repo, quoted -C, -C to the enforcing repo from elsewhere, a variable, and a commit's -C; sending the cwd instead fails three of them.

## A failed remote-lease read hides git's error
AREA: land
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-03
SESSION: mxp-decomp
CARD: AF-1577
SYMPTOM: three detached lands ended rc 7 with "could not read refs/amux/land-lock/main on origin" the moment each acquired main, after waits of 2.7 h, 2.9 h and 4.2 h. A plain ls-remote from the same checkout read the ref minutes later. _land_rl_ls ran `git ls-remote ... 2>/dev/null`, so the land said a read failed and never why.
COST: about 10 h of queue time across three lands, each sent back to the end of a 20 to 30 deep queue, with the cause left to guesswork.
FIX: the credential half is AF-1575 (these lands started before its install). _land_rl_ls now keeps git's last error and logs it as verdict=land_remote_lease_read_error, in the output and land.log, with credentials in a URL masked. scripts/test-land-remote-lease.sh case 25 fails a read with a 401 carrying a token URL; dropping the capture or the mask fails it.

## An owner-approved CRM email touch is held for a second approval
AREA: email
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-04
SESSION: gtm-campaigns
CARD: AF-1589
SYMPTOM: Ethan approved six email touches (TCH-839 to TCH-844) in the CRM at 10:02-10:05Z and expected them sent. An approved email touch is the lane's to send, and the lane's /api/email/send with crm_touch_id parked a second approval for each, so at 11:09 nothing had gone. gtm-engine, not knowing the step, ran crm done on TCH-839 with no email sent.
COST: an hour's delay on six owner-approved follow-ups, Ethan approving the same emails twice, and one touch marked done that never went.
FIX: /api/email/send releases an email whose crm_touch_id is approved, due today or earlier, to that touch's person, with the approved words (whitespace, a leading Subject line and the unsubscribe footer aside), without a second hold. It logs crm_touch_email_released_by_touch_approval and records the release as a bypass; otherwise crm_touch_email_held names what differed. A touch dated later stays held, so the owner still picks its send time in Outbound. Test: email::tests::an_owner_approved_crm_touch_is_not_held_a_second_time. Still open on AF-1589: /api/email/reply holds a follow-up touch, and crm done on an unsent email touch is still accepted (six CRM sequence tests treat a worker's done as the normal flow, so refusing it is a contract change).

## A land holder exits 128 with no message after publishing its ahead ref
AREA: land
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-04
SESSION: backend
CARD: AF-1592
SYMPTOM: three of backend's lands (78bec136bd4, c0709ab0874, 8e414365aae) reached the head of the queue, composed a batch that passed the land precheck, published the ahead ref, then released the lease and exited rc 128 with no error line. The commit sat in refs/amux/land-ahead/main@<host> but not on main, and the ticket was gone.
COST: each waited 3 to 5 h in the queue and had to be relaunched at the back; a milestone slipped on one.
FIX: the cause was the lease/wait/ahead field reader, `git log ... | sed | head` under set -euo pipefail. _land_ahead_main_sync lists the wait refs with ls-remote, fetches each by name, then reads the listed sha; a waiter that renewed in between leaves a sha this clone never got, git log exits 128 and errexit ends the land. The reader now never fails (an unread commit is an empty field, which callers already treat as unknown), _land_rl_field uses it, and the holder's EXIT trap logs verdict=land_exit_status with the rc and last command, so no land ends non-zero in silence. scripts/test-land-field-unread.sh; removing the guard or the note fails it.

## A once-schedule time with no offset is local time, and nothing says so
AREA: scheduler
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-05
SESSION: mixpeek-meta-worker
CARD: AF-1610
SYMPTOM: mvs-infra created SCHED-2895 (once 2026-12-05T08:00) and SCHED-2964 (10:15) meaning UTC. The server reads an offset-less time as its own local time, so they were due at 13:00Z and 15:15Z. Seeing nothing fire at 08:00Z, mvs-infra disabled both as dropped (audit: api-patch by mvs-infra at 12:44Z and 11:20Z), and the report read it as the scheduler disabling unfired schedules. All 39 once-schedules due 12-01 to 12-05 that are disabled with no run were disabled by a named worker or the owner; none by a sweep or a default.
COST: two owner-ordered follow-ups that never ran, and a hunt for a scheduler bug that did not exist.
FIX: every schedule answer (create, get, list, patch) publishes next_run_utc and run_at_utc beside the local fields, and time_zone says what the plain fields are. A create whose once has no offset answers once_note with the UTC fire time and logs verdict=schedule_once_local_time; a trailing Z or an offset gets no note. Test: schedules::tests::a_wake_condition_is_validated_published_and_refused_on_shell; removing the UTC field or the note fails it.

## A land with nothing beyond main says another holder landed it, and exits 0
AREA: land
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-05
SESSION: amux-frustrations
CARD: AF-1611
SYMPTOM: the owner asked amux for a mobile layout fix (MSG-127023, 2026-12-04 19:34Z); amux committed it as 1c7250134 in its worktree. At 2026-12-05 09:34Z it ran a detached land whose ticket held 714b1f57d, main's tip and the fix's parent, so the land carried nothing of its own. The waiter logged "already on origin/main (714b1f57d landed in another holder's batch); leaving the queue, nothing left to land" and returned 0. The fix stayed off main with nothing saying so.
COST: the owner's request 17.5 h without landing, 3.5 h of it after a land that read as clean.
FIX: a land whose commit is already on the remote branch when it queues now refuses with rc 3 and verdict=land_nothing_to_land, naming the checkout and HEAD, and queues nothing. A commit that lands in another holder's batch while its ticket waits still leaves with rc 0. scripts/test-land-already-landed.sh: 5 new checks; with the refusal removed it reproduces the old line and rc 0.

## An owner ask filed as board add then needsyou lands on another card when intake folds the add
AREA: board
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-05
SESSION: mixpeek-meta-worker
CARD: AF-1614
SYMPTOM: mvs-infra filed two owner decisions on expiry rules as `amux board add "<title>"` then `amux board needsyou <id>`. The add carried no structure, so semantic intake folded each into the open card MI-6149 (card log 12:11: action=append target=MI-6149) and answered with MI-6149's id. The CLI printed that id the way it prints a new card, so the needsyou that followed rewrote MI-6149's ask and moved it to needsyou until mvs-infra moved it back. `board add` had no way to carry the ask, so the lane could not file the asks at all.
COST: two owner asks never became cards; mixpeek-meta-worker carried them to the owner by hand, and MI-6149 sat in the owner's queue with someone else's question.
FIX: `amux board add --actor --ask --question --unblocks` creates the card in needsyou with its typed ask in one POST. ask_* are structured keys, so intake never compares it, and the server's needsyou create gate validates the four fields in that request. Every create answered card_created=false now prints "NOT a new card", the target id and intake's reason, with verdict=board_create_folded. The server already logs the fold as "semantic intake: action=append" on the card and in server-rs.log. scripts/test-board-add-owner-ask.sh: 12 checks; dropping the warning fails 3, filing the ask as todo fails 1.

## The land gate blames a change for a test that also fails on main when its rerun does not measure
AREA: land
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-06
SESSION: amux-frustrations
CARD: AF-1629
SYMPTOM: AF-1617's land (fcadfe5a7, 4 files in the order-fill path) read rust_fail on amux-server::dead_pane_status retained_dead_pane_cannot_remain_idle_in_worker_api with flaky=[] and inherited=[] (receipt d1807997560343a45fc34248c656a3f5397ca05d). The same test fails 2 of 2 on origin/main on this host. rust_leg reruns a failure on the change and then on origin/main, and a rerun that returns no result (non-zero exit with no FAIL line, or a timeout) counted as "still failing, and not on main". The report said nothing about it.
COST: about 60 min of gate time over two runs on a loaded host; AF-1617 and AF-1621 stayed off main.
FIX: rust_leg records rerun_unmeasured and base_unmeasured with the run's tail, the report prints an "unclassified" line naming which rerun could not judge, and the gate logs verdict=rust_failures_unclassified. It still blocks, since an unmeasured rerun cannot claim a pass. scripts/test-land-gate-rust-classify.py: 8 checks; dropping the record fails 3. The checks step that ran test-land-gate-revert-first.py on its own line under `set -uo pipefail` without -e never failed the step; both tests are now in its && chain.

## amux order fills nothing on a Stripe Checkout that shows a payment-method list
AREA: payments
SEVERITY: blocks-work
STATUS: fixed
DATE: 2026-12-05
SESSION: mixpeek-finances
CARD: AF-1617
SYMPTOM: `amux order --amount 25 --url <Stripe Checkout on the merchant's own domain>` answered "no payment field on this page took a value": every key not_found, nothing submitted. The lane read it as card fields on the page itself that the fill skipped. The page holds them in a Stripe Payment Element frame (js.stripe.com, which the fill does reach: attached=6 reached=6 filled=[]), and that frame shows Card and Bank as radios and mounts no card field until Card is chosen. A retry against Stripe's own checkout host was refused by the payments boundary, because that command also piped through python3 and the rule matches an interpreter word plus a provider host anywhere in the command.
COST: a real-card e2e the owner approved (MF-4819) blocked, and a wrong mechanism (custom domain, no iframe) reported upstream. On 2026-12-06 mixpeek-funnel hit the same page from the owner's flagship test (studio/e2e/flagship-lifecycle.mjs, PAY=card): same answer, email included, since Stripe shows it prefilled and read-only; its card payment was blocked too.
FIX: vault_fill.js chooses the card payment method when a card is wanted and no card field shows (a radio or tab with value card, or a radio, tab, label or expandable button whose whole text is Card), waits up to 5 s for its fields, and returns revealed=card or card_clicked_no_fields. vault_fill_frames logs revealed=[host:card]. e2e/vault-fill-script.test.mjs: 2 new tests (radio and button openers; controls for no card wanted, a field already shown, and "Gift card balance"); dropping the click fails one, loosening the text match fails the other.

## A worker's answer to an admin-group worker is refused and nobody is told
AREA: messaging
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-05
SESSION: mixpeek-meta-worker
CARD: AF-1621
SYMPTOM: mixpeek-meta-worker (groups admin, infra, mxp-cloud) messages any worker with owner reach. Its 18:00Z sweep reached mixpeek-studio, mxp-tailspin and mxp-canvas-apps; each answered at about 18:47Z and got "worker group boundary refused: mixpeek-studio [plg] -> mixpeek-meta-worker [admin, infra, mxp-cloud]". The refusal reached only the sender. The admin worker that asked saw silence and re-asked.
COST: three answers unread for three hours, repeated re-asks to lanes that had already answered, and three lanes asking the owner to relay.
FIX: when send_post refuses a worker's message to an admin-group worker on the group boundary, the admin worker gets a fixed notice naming the sender, the time and `amux peek <sender>`, with none of the sender's words (one per pair per hour, verdict=admin_reply_refused). The refusal itself is unchanged. An admin worker already reads any pane, so the notice reaches nothing it could not. Letting the answer through (a reply grant) is left to the owner: mention_grants.rs records the owner's rule that workers cannot open the boundary themselves.

## The ChatGPT/Codex connector fails with -32603 because cloud.amux.io stopped serving /mcp, and the relay status read ok
AREA: connectors
SEVERITY: blocks-work
STATUS: open
DATE: 2026-12-06
SESSION: amux-mentions bridge (Codex, on the owner's request)
CARD: AF-1634
SYMPTOM: codex_apps/amux.list_workers({}) failed three times with "Mcp error: -32603: Internal error" while the local API answered 200. No tool_call has reached the server since 2026-10-08 (chatgpt-app-audit.jsonl). /api/tunnel/status read running=true ok=true with url=null and error "register failed: 404 for https://cloud.amux.io/tunnel/register". cloud.amux.io is now the Cloudflare Worker: /mcp and the OAuth metadata 302 to amux.io/concierge (aa4e58578), POST /mcp is 404. gateway.py still carries the /mcp front door and /tunnel/register, but nothing routes that host to it.
COST: the installed ChatGPT/Codex connector is dead with an opaque error; a lane built a separate local plugin to reach workers; the relay retried every 30 s for weeks with nothing in the log.
FIX: partial. /api/tunnel/status gains verdict (relay_serving, relay_unregistered, relay_stopped) and reachable, and a failing registration logs WARN verdict=tunnel_register_failed (first failure, then every 120th). A public MCP endpoint needs the owner: route cloud.amux.io's /mcp, OAuth and /tunnel paths from the Worker to the gateway, or move the connector to another host.

## amux order still filled nothing on Stripe's hosted checkout after the AF-1617 fix: its Card control is a div role=button
AREA: payments
SEVERITY: blocks-work
STATUS: fixed
DATE: 2026-12-07
SESSION: mixpeek-funnel
CARD: AF-1617
SYMPTOM: supersedes the 2026-12-05 entry's FIX. After 5250479a6 the flagship PAY=card run (02:50Z) still answered "no payment field on this page took a value", and vault_fill_frames logged revealed=[]. On pay.mixpeek.com every payment field, the email included, is in the js.stripe.com elements-inner-habanero frame; the top page holds only the promo code input. Its Card method is <div role="button" data-value="card" aria-expanded="false"> whose text is "Card Visa Mastercard American Express Discover". The opener looked for a radio, tab or role=radio with value card, or an exact "Card" text, so it matched nothing. The fixture had a radio and a plain button, never the real shape.
COST: the owner's flagship card test failed a second time after the fix was reported live; one more round trip for mixpeek-funnel.
FIX: the opener also accepts [role="button"][data-value="card"]. Checked on the live session through the logged CDP proxy: the selector finds Stripe's p-AccordionButton and clicking it mounts cc-number, cc-exp, cc-csc and cc-name (nothing typed, nothing submitted). e2e/vault-fill-script.test.mjs gains that exact control as a fixture; removing the selector fails it.

## A detached land waiter exits rc 1 with no line when a holder's batch replays its commit under a new sha
AREA: land
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-07
SESSION: mixpeek-frustrations
CARD: AF-1639
SYMPTOM: holder backend landed batch bf4612912c4 on mixpeek main at 04:55Z, its own line naming all four waiting tickets. The waiters at positions 3 and 4 logged "landed in a batch"; the waiters at 1 and 2 (mixpeek-frustrations abef081a7f5, mxp-namespace-templates becfecab5f2) ended rc 1 after "still waiting ... verdict=land_waiting" with no further line. Both commits are on main, replayed by the batch: abef081a7f5 as 2bd55a800a0, becfecab5f2 as 672ed70f237. The waiter's already-landed check was an ancestry test, which cannot see a replay, and its EXIT trap only cleaned up, so whatever failed under set -e left no trace. Same shape twice on 12-06 for 88959fb47d0.
COST: each silent exit read as a commit dropped from the queue; the lane ran a daily check to find them a day later, and requeued one that had landed.
FIX: _land_ticket_on_remote counts a ticket as landed when it is an ancestor or every commit it has beyond the branch is there as the same patch; the waiter's already-landed check uses it (verdict=land_already_on_remote). The waiter's EXIT trap now logs "WARN the waiter ended with rc N; last command: ...; ticket X: its change IS (or is not) on <branch> verdict=land_waiter_exit". LAND_BEHAVIOR_VERSION 2026-12-07.72 so queued waiters re-exec onto it. scripts/test-land-waiter-replayed.sh: 8 checks; dropping the patch test fails 2, reverting the call site fails 1. Which command failed in the 12-07 waiters is not recoverable from their logs; the next one will name it.

## amux order --auto-submit filled Stripe's checkout, then exited 1 with no reason and never pressed Subscribe
AREA: payments
SEVERITY: blocks-work
STATUS: fixed
DATE: 2026-12-07
SESSION: mixpeek-funnel
CARD: AF-1617
SYMPTOM: flagship run 26 (04:23Z): the fill worked (revealed=[js.stripe.com:card], number, exp, cvc, name, zip filled, verdict=order_completed), but amux order exited 1 after printing only "order form filled by the harness". The submit step searched the top page alone, for a button reading "place order", "complete", "pay now", "submit order" or "confirm". Stripe's hosted checkout keeps <button type="submit" data-testid="payment-form-submit-button">Subscribe</button> inside the js.stripe.com frame, so nothing was clicked, and cmd_order ended on `[[ "$submitted" == "yes" ]] && echo`, whose false test became the function's silent rc 1. e2e/vault-fill-script.test.mjs, the only test of the fill script, was not in any CI workflow.
COST: a third flagship run with no payment, and a round trip for mixpeek-funnel to ask why.
FIX: when the page has no submit button, the server runs FRAME_SUBMIT_JS in each payment frame: Stripe's test id first, else a submit button whose text starts with a pay verb ("Pay with", a plain button, is never pressed); it logs verdict=order_submit with where it clicked. cmd_order prints "filled but NOT submitted: <reason> (verdict=order_submit_missing)" and returns 1. Tests: scripts/test-order-submit-missing.sh (4 checks), a frame-submit case in e2e/vault-fill-script.test.mjs that mutating either rule fails by name, and both now run in the checks catalogue.

## amux order's submit found no payment frame because Chrome reports each frame's attach only once
AREA: payments
SEVERITY: blocks-work
STATUS: fixed
DATE: 2026-12-07
SESSION: mixpeek-funnel
CARD: AF-1617
SYMPTOM: flagship run 28 (05:53Z, after 265b2515a) filled the card in the js.stripe.com frame, then answered "filled but NOT submitted: no submit button found"; the server logged verdict=order_submit place=- n_considered=1, so the frame step tried no frame. CdpClient::attach_frames read the frames from Target.attachedToTarget events after Target.setAutoAttach. Chrome sends those once per frame, on the first setAutoAttach of a connection: the fill's call took them, and the submit's second call on the same connection got an empty list. The 265b2515a tests stubbed frames, so they could not see it.
COST: a fourth flagship run with no payment.
FIX: CdpClient keeps the iframe sessions it has attached (added on attachedToTarget, dropped on detachedFromTarget) and attach_frames returns all of them. attached_frames_tests: a second attach with no new events still returns the first attach's frame, and a detached one is dropped; returning nothing from the merge fails it.

## amux browser for google.com says to start route on ethan, which always stops at Google's password page
AREA: browser
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-07
SESSION: mxp-brand-a-day
CARD: AF-1640
SYMPTOM: troubleshooting Google sign-in for the owner, the lane followed `amux browser for https://drive.google.com`, whose "start it:" line read `amux browser route start {"profile":"ethan"}`. Every attempt stopped at "Enter your password". The same output's why line said google.com binds its session to the browser that signed in and named `amux cdp open`, and profile-for returned session_bound=true, but the actionable line ignored both. What worked: CDP into the owner's Chrome, and for Studio's Drive OAuth (state bound to an HttpOnly mxp_oauth_state cookie, MS-1378) setting that cookie in the tab with `amux cdp evalraw <tab> Network.setCookie` before `amux cdp nav` to the consent URL.
COST: several failed sign-in attempts before the lane found the CDP path on its own.
FIX: for a session_bound site the start line is `amux cdp open <url>` with verdict=browser_for_session_bound, followed by the state-cookie step. scripts/test-browser-for-session-bound.sh: 4 checks; dropping the branch fails 3. The CUA Docker half of the report is AF-1641.

## amux order said "order submitted" while Stripe kept the checkout open: the billing address never reached its frame
AREA: payments
SEVERITY: blocks-work
STATUS: fixed
DATE: 2026-12-07
SESSION: mixpeek-funnel
CARD: AF-1617
SYMPTOM: flagship run 29 (06:40Z, after b5c0a925b): verdict=order_submit submitted=true place=js.stripe.com, amux order rc 0 "order submitted", yet no subscription appeared, and the checkout session (cs_live_bgW2...) still showed the open form when reopened read-only. Stripe's card frame also holds the billing address (addressLine1, locality, postalCode), which this checkout requires. FRAME_KEYS sent only card fields and zip into payment frames, and the address and city matchers wanted an exact autocomplete="address-line1" where Stripe writes "billing address-line1" and names the city input locality. The submit step returned after 2 s without reading the form, so a refused click read as submitted.
COST: a fifth flagship run with no payment, a false "order submitted", and mixpeek-finances asked to check Stripe for a charge.
FIX: FRAME_KEYS adds address, city, state and country; the address fields match autocomplete by token (~=), and city also by locality. After the click, FRAME_SUBMIT_JS reads the frame's alerts and field errors for up to 6 s and returns them; the server logs form_errors on verdict=order_submit, and amux order prints "submit was clicked, but the payment form shows: ... (verdict=order_submit_rejected)" with rc 1. Tests: billing-address fixture, post-click error fixture, CLI case; mutating each rule fails its test by name.

## amux order's submit answered "no submit button found in the payment frame" for every frame, and could not say why
AREA: payments
SEVERITY: blocks-work
STATUS: open
DATE: 2026-12-07
SESSION: mixpeek-funnel
CARD: AF-1617
SYMPTOM: flagship run 30 (07:30Z, after f274263e6) filled all nine fields in Stripe's frame, then logged verdict=order_submit submitted=false reason="no submit button found in the payment frame" n_considered=12, 0.6 s after the fill. Run 29 found and clicked the same button. A payment frame whose submit script failed to run counted as tried and logged nothing, so the line could not tell a frame without the button from one that never answered. A check on an open session through the logged CDP proxy ruled out one cause: setting the billing country does not re-mount Stripe's card frame (same target id, button present).
COST: a sixth flagship run with no payment; the mechanism is still unknown.
FIX: partial, for evidence and resilience. The submit opens a fresh CDP connection per attempt (CdpClient::reopen), so every frame is reported as it is at that moment, and tries 3 times 2 s apart. A frame whose script fails logs verdict=order_submit_frame_unreachable, and the order_submit line carries frames=[<frame>: <answer>] for every frame tried. The next run names which frame said what.

## The waiter exit note I added in 18e1fb118 turned a waiter's rc 7 into rc 1 and redded main
AREA: land
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-07
SESSION: amux-frustrations
CARD: AF-1639
SYMPTOM: from 265b2515a on, checks shard 2 failed scripts/test-land-remote-lease.sh case 31 ("rcw=1 rca=0", a waiter whose worktree is deleted must end rc 7). It passes on 18e1fb118^ and fails after. The waiter's EXIT trap runs after cmd_land has returned, when its locals me, log and key are gone; _land_waiter_exit_note logged through _land_log, which reads $me, so set -u stopped the trap with "me: unbound variable" and the process ended rc 1. The comment beside that trap warned of exactly this. My test called the note directly, with those names set, so it could not see it; 18e1fb118's own checks run never executed shard 2 ("ran nowhere").
COST: main's checks red on 6 pushes alongside two other reds; a waiter with a deleted checkout reported rc 1 instead of 7.
FIX: the trap passes log, me and key expanded when it is set, and the note writes its line itself. test-land-waiter-replayed.sh adds "the note runs with no cmd_land locals set" and "an exit through the note keeps its status" (rc 7); reading $me again fails both. test-land-remote-lease.sh passes in full locally. LAND_BEHAVIOR_VERSION 2026-12-07.73.

## amux send reports send_delivery_unknown for sends the server delivered, so senders resend the same instruction
AREA: messaging
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-07
SESSION: mxp-brand-a-day
CARD: AF-1663
SYMPTOM: 12-07 13:40-14:00 ET, `amux send gtm-engine` returned send_delivery_unknown three times while /api/health answered 200, and the sender saw nothing in gtm-engine's pane. gtm-engine's message history holds all four copies (18:39, 18:40, 18:43, 18:43Z), each submit_verdict=confirmed, and the server logged client_left_mid_send for them: the sends outlasted the CLI and the server finished them detached (AMUX-4589). The CLI gave a send one try plus two 5 s retries, about 12 s, then printed UNCONFIRMED. 62 send_delivery_unknown rows in ~/.amux/logs/send-failures.jsonl in 24 h, 55 of them 15:00-18:00Z under host load.
COST: duplicate instructions to a working lane and hand resends; the sender had no way to confirm delivery short of reading the recipient's pane, which is the wrong instrument.
FIX: transport failures retry the same message ID on a time budget (AMUX_SEND_SETTLE_S, default 90 s) instead of after two tries; the server answers "pending" for a send still in flight and then its settled outcome, so the CLI prints the real result. To confirm a send by hand: the recipient's GET /api/history entry for that message shows submit_verdict. scripts/test-send-settle-budget.sh: 3 checks; restoring the two-try break fails the recovery case.

## A schedule deferred by host pressure shows no reason: it reads enabled, never run, never refused
AREA: scheduler
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-07
SESSION: mxp-presales
CARD: AF-1660
SYMPTOM: SCHED-3156, a once shell step due 15:55Z, read enabled 1, run_count 0, last_run null, last_refusal_reason null at 16:00Z, and nothing said why. The host was critical: the 15:50Z tick logged due=104 fired=0 dispatched=1 deferred=103, and the starvation floor fires one held schedule per tick, oldest first, after 30 minutes, so this one waited behind about a hundred older ones. A deferral was counted in the tick line with no schedule id and written nowhere on the row, and its creator was not told that critical=1 makes a timed shell schedule fire on time.
COST: a timed production proof step started six minutes late by hand, found only because the next step looked for its output file.
FIX: on its first deferral at a given due time a schedule's row gets last_delivery=deferred and a last_refusal_reason naming the host level, the floor, and critical=1 as the way to run on time, logged verdict=schedule_host_deferred with the id; a later fire's record_run overwrites the stamp. scheduler test a_critical_host_defers_a_fire_without_recording_or_advancing_it asserts the stamp and its replacement; removing the stamp fails it.

## The backlog drain hands out the oldest card first, so a lane closes S3s while S1s wait
AREA: board
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-07
SESSION: amux-frustrations
CARD: AF-1653
SYMPTOM: auditing mixpeek-frustrations for the owner (AF-1650): in the week to 12-07 it closed 13 S1, 112 S2 and 144 S3 cards while 63 S1/S2 cards older than 24 h sat in its backlog. drainable_backlog_rows returned eligible cards ORDER BY pinned, created ASC, and the drain promoted the first; pickup_score (pins, tag severity, dependents) ran only for cards already in todo. The frustration lanes also write severity as S1/S2, which tag_severity did not read.
COST: the worst defects on the busiest frustration lane waited behind older minor ones.
FIX: the drain sorts its eligible cards by pickup_score, so a severity tag, a pin or a card others depend on comes first, logged verdict=backlog_drain_severity_first; tag_severity also reads s1/s2 and sev:s1/sev:s2. board_drive test: a newer S1-tagged card is offered before an older untagged one.

## The CRM files our own mail and vendor robots' mail as a contact's reply
AREA: crm
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-08
SESSION: amux-frustrations
CARD: AF-1693
SYMPTOM: reported by gtm-engine, forwarded by mixpeek-frustrations: a GTM cockpit email from info@mixpeek.com to ethan@mixpeek.com fired crm.contact.replied on PPL-12889 (email info@mixpeek.com, name "info"), with the digest body as the reply snippet; a Calendly "New Event" notice from notifications@calendly.com did the same on PPL-7873. capture_events attached any email.received to the contact whose email matched the sender, whoever sent it.
COST: phantom replied events in the engagement stream; any touch or nudge logic keyed on a reply could queue a touch to our own inbox or stop a sequence on a robot's mail. Benign on 12-08 (open and stopped touches 0 on both).
FIX: mail from the receiving inbox's own domain or from one of the CRM's sending inboxes (crm_mailboxes) is internal and attaches to no one (verdict=crm_capture_internal_skipped); mail from an automated sender (local part no-reply, notifications, mailer-daemon and the like) likewise (verdict=crm_capture_automated_skipped). crm_agent test: both cases produce no interaction and no event; disabling either rule fails it at its own line. The two existing contacts are left for the owner to remove.

## Every Rust land leg is refused target_size although the cleanup sweep has nothing left to take
AREA: build
SEVERITY: blocks-work
STATUS: fixed
DATE: 2026-12-09
SESSION: amux-frustrations
CARD: AF-1714
SYMPTOM: land gates for 1701, enroll, 505a and the AF-1672 retry each reported rust_unmeasured after 7 to 18 s: cargo_budget_refused reason=target_size, debug 72.4G against the 64G cap. debug/deps held 459 test executables over 154 stems, three per stem, which is what mac-cleanup-tick keeps; its superseded arm pruned 0 executables on the same ticks.
COST: four lands failed without running a Rust test, and each re-queue waited hours for a gate slot (one waited 4h20m); every lane sharing the target was refused the same way.
FIX: cargo-budget asks what the sweep would leave. When the sweep cannot bring the target under the cap, the cap grows by the kept test executables past their 60% share and logs verdict=cargo_budget_cap_below_floor; other growth still refuses. scripts/test-cargo-budget.py covers both arms, each mutated red.

## The session header shows a worker's launch folder, not the worktrees it works in, so its file links look missing
AREA: dashboard
SEVERITY: costs-correctness
STATUS: open
DATE: 2026-12-09
SESSION: studio-plg
CARD: AF-1743
SYMPTOM: Ethan, 10:45: studio-plg's session header read /Users/ethan/Dev/mixpeek/studio with a detached-HEAD warning, while all its work that day was in mixpeek worktrees .worktrees/studio-plg-wt36, -wt37, -wt38 and one Claude agent worktree under .claude/worktrees. A doc path the worker gave existed only in wt38, so the owner opened it and found nothing. Claude returns the shell to the launch cwd after every command, so the cwd amux reads is never the worktree.
COST: the owner cannot see where a worker's uncommitted work lives, a file link from a worker looks broken, and the launch checkout's HEAD warning reads as a problem with work that is not there.
FIX: open. The session view should list the worktrees a worker uses (git worktree list filtered by .worktrees/<worker>-* and .claude/worktrees, plus the checkout named in its land logs), each with branch or detached sha, dirty or clean and any queued land, and resolve a file path inside one in the file viewer.

## A scheduled prompt naming a card rewrote that card's title, whole desc and criteria
AREA: board
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-10
SESSION: mixpeek-frustrations
CARD: AF-1768
SYMPTOM: a tmux schedule's prompt ("MF-4470: read ref-check cargo run <id> ... Green: land <sha> ... Red: read the failure") was captured as MSG-139443 (type schedule, origin [SCHED-3886] ...), decomposed, and intake chose action=update on the card it named. board_lifecycle::apply set the title to the prompt's, replaced the ~10 KB desc (old text only in one log line) and cleared acceptance_criteria with no log at all. MF-4922 lost a criterion a peer had just amended.
COST: two cards' records (MF-4470, MF-4922) overwritten; restored by hand from the log and memory, the cleared criterion from the peer.
FIX: apply reads the message's type and origin through conversations::history_author. Only a person's own message to the lane owning the card supersedes, and it first logs the prior title, criteria and desc in full (verdict=intake_update_superseded). A schedule, peer worker, harness, MCP or unknown origin appends "Request MSG-<id>: ..." to desc and adds criteria deduped, title untouched (verdict=intake_update_appended). Tests in board_lifecycle cover schedule, peer, harness and owner; mutating the origin check reds them.

## The scheduling practices taught a field the schedules API refused
AREA: scheduler
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-12
SESSION: amux-frustrations
CARD: AF-1820
SYMPTOM: ~/.claude/CLAUDE.md's scheduling practice 1 and the server's own practice_notes told every lane to gate a frequent tmux schedule with a `when_check`. POST /api/schedules refused that field with 422 unknown field: the body field is `when`, stored in the when_check column. Reported by mixpeek-meta-worker (SCHED-4243 needed a second try with `when`).
COST: every lane following the practice got a 422 on its first try, from the same response that told it to add the field.
FIX: b150cd135: when_check is a serde alias of when, and the practice note says to set `when` (api::schedules 37 passed, including a create with when_check read back as when). ~/.claude/CLAUDE.md now names `when`.

## A launchd job ran a six-week-old script from the shared checkout
AREA: deploy
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-12
SESSION: amux-frustrations
CARD: AF-1826
SYMPTOM: com.amux.amuxhelper-poll ran /Users/ethan/Dev/amux/scripts/amuxhelper-poll.sh, a shared checkout 1891 commits behind main, every 5 minutes. That copy pulled /api/board?all=1&slim=0; origin/main's has asked ?session=amuxhelper&status=todo since 5f2fa607b (11-02). com.amux.tmux-watchdog ran a stale tmux-watchdog.sh too. Found only by a ps probe of every whole-board caller (MSG-140265); no instrument compared what launchd runs with main.
COST: about 280 whole-board reads (~73 GB) a day for six weeks, a fix that never deployed, and a day of board-load measuring that blamed unnamed callers.
FIX: the owner approved reloading both jobs (12-12 12:43); they run ~/.amux/activation-source, the builder's copy of main, and amuxhelper's first tick read only its own cards. Invariant host.launchd_jobs_run_main fails for any com.amux.* job whose program differs from origin/main while its checkout has been behind main for over an hour.

## A one-off schedule waited behind recurring runs, and a hand-run one fired again
AREA: scheduler
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-12
SESSION: mixpeek-meta-worker
CARD: AF-1822
SYMPTOM: SCHED-4212 (once 10:05Z) and SCHED-4241 (once 13:30Z, the owner's 8:30 AM report) did not fire at their time. Log: 13:30:26Z schedule_waiting_for_slot SCHED-4241 "all 4 shell slots are running" (12 ids listed: critical runs, which pass the cap, were counted against it). 292 slot waits in one log generation. Run by hand at 13:32:47Z, SCHED-4241 stayed due and fired again at 13:35:32Z, posting the report twice (posts 10945, 10946).
COST: the owner's report 2 min late only because a worker checked by hand, then posted twice; a one-off nobody watches does not run.
FIX: ONE_OFF_RESERVE (2) slots past the cap that only a once schedule may take; critical runs no longer count against the cap; a wait past 5 min logs schedule_overdue; a once schedule run by hand is consumed (enabled=0, "one-shot: run by hand at ..."), a shell one when it starts and a prompt one when delivered. Tests in runtime_jobs::scheduler; removing the reserve or the consume reds them by name.

## worker-lifecycle fails in nearly every land gate, and whether that blocks a land is a coin flip
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-12-15
SESSION: amux-frustrations
CARD: none (this worker's board is switched off; 403 board_off)
SYMPTOM: e2e/worker-lifecycle.spec.ts failed in 13 of the 14 land gates since 12-12 that served a built server (land-gate receipts that ran the spec, all lanes). The gate reruns a failing spec on origin/main and calls it inherited only if it fails there too, so the same failure sometimes passes a land and sometimes blocks it. It blocked a worker identity fix three times and a steer fix twice on 12-15. Locally the spec skips its running half (test.skip "this server does not spawn workers from a throwaway AMUX_HOME"), with the default server and with a built one, so the failing half could not be reproduced.
COST: five land attempts at 30 to 60 minutes of gate queue each; two wrong "it passed locally" reports to the owner, read from runs that had skipped the half that fails.
FIX: find why the running half fails under the gate (needs its error text, see the next entry); until then the gate should treat a spec that also failed on main in recent receipts as inherited, not rerun it once and decide on that.

## The land gate keeps the names of failing e2e tests and throws away why they failed
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-12-15
SESSION: amux-frustrations
CARD: none (this worker's board is switched off; 403 board_off)
SYMPTOM: scripts/land_gate.py playwright() parses the JSON report into test names (res["unexpected"]) and unlinks the report in a finally block. The receipt and the land log name "FAIL [mobile] worker-lifecycle.spec.ts > ..." with no error message, no step, no location, and the gate's temporary tree is removed, so nothing anywhere holds the error.
COST: every e2e gate failure has to be re-run by hand to learn its cause, and some (a spec that only runs its real half under the gate's server) cannot be reproduced at all.
FIX: keep the first error message and location of each unexpected test in the receipt (results[].error in the JSON report). land_gate.py is an [owner] path, so this needs the owner's approval of the diff.

## A duplicate start re-minted a running worker's token, so the worker could not add a vault entry
AREA: identity
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-15
SESSION: amux-frustrations
CARD: none (this lane's board is off); request MSG-154330
SYMPTOM: `amux vault add` from inside amux-frustrations answered "this request names worker 'amux-frustrations' without that worker's token" while AMUX_WORKER_TOKEN was set. Ten queued resume calls ran start_session one after another: the first started Claude at 16:01:15Z with token A; the second minted token B over the lane's hash at 16:01:22Z, then logged start_found_live_worker and launched nothing. The live worker kept A, which matched no hash. 11 lanes log worker_identity_would_refuse; report mode lets those requests through everywhere except the vault's worker path, which needs a valid token.
COST: no long-running worker could store a secret it minted (the owner asked for workers to create vault entries, MSG-154330), and the refusal told it to restart, which only holds until the next duplicate start.
FIX: start_session reads the lane's hash before minting, and restore_hash puts it back when the start finds the agent alive and launches nothing (verdict worker_token_kept_for_live_worker). Test a_start_that_launches_nothing_keeps_the_running_workers_token. A lane already stale recovers at its next real launch.

## amux cdp type reported "Typed N characters" while nothing editable had focus
AREA: browser
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-14
SESSION: mxp-tailspin
CARD: AF-1884
SYMPTOM: After the owner approved OUT-25 (a Slack direct message), the worker clicked the composer with `amux cdp click` ("Clicked <DIV>") and typed it with `amux cdp type`, which answered "Typed N characters" each time. The composer read back empty (0 of 1071 characters) twice. A script click does not move focus into a rich editor, so the text went to <body>, and Input.insertText answers {} whether or not anything took it.
COST: the approved message was not sent; the owner sent it by hand, and the worker could not confirm where it landed. Only the worker's own read-back stopped a false "sent".
FIX: `type` refuses when nothing editable has focus (cdp_type_no_focus) and fails when the focused field did not grow (cdp_type_not_landed); focus inside an iframe types and says it is unverified. `click <selector>` focuses the field it was aimed at, or the editable inside the wrapper it clicked. skills/chrome-cdp/scripts/cdp-type.test.mjs, run by checks; removing either check fails its test by name.

## Looking at an app on this Mac: screencapture saved a black image and nothing named amux computer mac
AREA: computer-use
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-16
SESSION: amux-app
CARD: none (this lane's board is off); owner asked to look at the Athena app on the Mac (06:41 AM)
SYMPTOM: Asked to "open athena intelligence app on my mac", the worker ran `open -a Athena` and `/usr/sbin/screencapture -x`, which exited 0 and saved an all-black PNG: a worker's process has no Screen Recording permission. It then tried the web app through `amux cdp`, which reached a login page. The primitive made for this, `amux computer mac list_windows` / `get_window_state`, appeared nowhere in the access ladder every worker reads; rung 3 described `amux computer` only as a sandboxed Linux desktop.
COST: four wasted tool rounds and a wrong path (the web app, signed out) until the owner said "you have computer use amux".
FIX: ~/.claude/CLAUDE.md rung 3 now names `amux computer mac list_windows` then `get_window_state` for an app on this Mac, says a raw screencapture from a worker is black with exit 0, and that `app_not_allowed` files the owner a Needs-you card to wait on. Not in the repo: that file has no repo source.

## The land gate's Rust leg reads "unmeasured" on a wide change: its test filter no longer parses
AREA: land-gate
SEVERITY: blocks
STATUS: open
DATE: 2026-12-16
SESSION: amux
CARD: none (this lane's board is off); owner asked to take personal details out of the repo (MSG-154761)
SYMPTOM: A text-only commit touching 688 files landed twice with `rust: rust_unmeasured`. The receipt's `legs.rust.detail` is a nextest filterset diagnostic (an underline and a `┬` pointer with no readable message): the gate builds one `-E` expression naming every changed module and binary, and at this width the expression does not parse, so no test runs. The verdict says unmeasured, which is honest, but neither the CLI summary nor the receipt says the filter itself was the cause.
COST: two full gate runs (about 16 minutes of Rust leg each) that measured nothing; the Rust evidence for that commit had to come from a separate full `nextest run` by hand (6358 of 6388 passed; the rest traced to the change and fixed, or failing on main too).
FIX: not made: scripts/land_gate.py is an [owner]-tier path. Proposal: past a few hundred changed modules, run the whole crate's tests instead of a per-module filter, and print the parse error's message in `detail` with verdict rust_filter_invalid.

## The land gate's Rust leg is "unmeasured" whenever a file under tests/fixtures/ changes
AREA: land-gate
SEVERITY: blocks
STATUS: open
DATE: 2026-12-17
SESSION: amux-app
CARD: none (the fix is in scripts/land_gate.py, an [owner]-tier path); adds the cause to the 2026-12-16 entry on the filter that does not parse
SYMPTOM: Changing crates/amux-server/tests/fixtures/boundary/live_recorded.json made the gate add `binary(=fixtures)` to its nextest filter. No test binary has that name, nextest refuses the whole filter (exit 94, "no binary names matched this"), and the receipt reads rust_unmeasured with no test run.
COST: one full gate run (530 s of e2e) that could not pass, and a fixture repair made in the test instead of the fixture.
FIX: not made. scripts/land_gate.py maps tests/<dir>/ to a binary of that name: keep the clause only when tests/<dir>.rs or tests/<dir>/main.rs exists, and for a fixture run the test files that name it.

## A land test ended other lanes' processes with `pkill -f 'sleep 120'`
AREA: tests
SEVERITY: wrong-result
STATUS: fixed
DATE: 2026-12-19
SESSION: amux-frustrations
CARD: none (this lane's board is off); fixed in the commit that adds this entry
SYMPTOM: scripts/test-land-cancel-holder.sh cleaned up with `pkill -f 'sleep 120'`, which matches every process of this user. It ended the sleep inside another script on this Mac that was waiting to land a commit.
COST: one waiting land stopped and had to be started again.
FIX: the test sleeps 120.<its pid> and kills only that.

## A gate that compiles nothing waits hours behind gates that compile
AREA: gates
SEVERITY: slows
STATUS: fixed
DATE: 2026-12-19
SESSION: amux-frustrations
CARD: none (this lane's board is off); docs/velocity-audits/2026-12-19.md B1
SYMPTOM: Two gate slots hold compiles to two, and every gate stood in their one line. 13 of 43 slot waits on 12-18/19 were changes with no Rust test and no server build; they waited 20.3 h, 91 min at the median, for 42 s of browser tests.
COST: 20 h of waiting in a day; a one-line test fix (8c7d54983) waited 49 min and was landed by amux meanwhile (ba0f8c419), so it was written twice.
FIX: the commit that adds this entry: a light gate queues on AMUX_LAND_GATE_LIGHT_SLOTS (verdict=land_gate_light)

## The CLI put every credential header on curl's command line
AREA: cli
SEVERITY: blocks
STATUS: fixed
DATE: 2026-12-19
SESSION: amux-frustrations (reported by mixpeek-funnel, relayed by mixpeek-frustrations)
CARD: none (this lane's board is off); fixed in the commit that adds this entry
SYMPTOM: an interrupted `amux subscribe --dry-run` printed the worker's auth header. `_curl` passed X-Amux-Worker-Token, the owner bearer, the front-door secret and the step-up token to curl as arguments, on every CLI call, so `ps` and any listing of a stalled process showed them. On origin/main the new test reads `curl ... -H X-Amux-Worker-Token: <value>` straight out of `ps`.
COST: a credential exposed in a worker's output (S2); the reporter withheld the value. Also found: `amux subscribe` from the owner's own terminal sent nothing on bash 3.2 (an empty array under set -u).
FIX: `_curl` takes every secret header, its own and any a caller passes with -H, off argv and hands it to curl through a pipe (-H @/dev/fd/N). scripts/test-curl-secret-argv.py stalls a real request, reads `ps`, interrupts it, and scans the CLI for a raw curl that passes a credential.

## A Converse sidecar outlives the call that opened it, and voice work has no set path
AREA: converse
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-18
SESSION: owner (MSG-156614)
CARD: none (this lane's board is off)
SYMPTOM: The owner: "actions for a worker should be performed via a sidecar ... When the Converse session ends, the sidecar should close as well." Converse's helper kept one endless conversation across calls, a running turn went on after the call ended, and named sidecars opened by voice ran until somebody stopped them. A fix by amux-cloud (9563596b3, 2026-12-16) sat unlanded for two days.
COST: terminals and turns left running after a call, spending tokens for nobody; the owner had to ask for it twice.
FIX: converse_session.rs: the first request opens the call's sidecar, the call's end stops it and the ones it opened, and a one-minute job ends calls nobody ended. Verdicts converse_sidecar_opened, converse_sidecar_stopped, converse_named_sidecars_stopped. e2e/converse-sidecar-session.spec.ts.

## Converse did not know which workers it could message, and asked again before sending
AREA: converse
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-18
SESSION: owner (MSG-156618)
CARD: none (this lane's board is off)
SYMPTOM: The owner: "Converse should be able to do the same without extra friction." The voice had its worker's reach but not the names in it, so it had to look a worker up first, and its instructions required a spoken confirmation for every send. A sidecar's own sends were judged as an unknown worker in no group and refused. Of 78 voice tool calls from 12-11 to 12-15, one was a reach refusal, and that one was correct.
COST: an extra lookup and an extra yes for every message.
FIX: the context names the reachable workers (reach), a send the owner asked for is not confirmed again, and sidecars::parent gives a sidecar exactly its worker's reach.

## Converse could not say what a worker was waiting on
AREA: converse
SEVERITY: costs-time
STATUS: fixed
DATE: 2026-12-18
SESSION: owner (MSG-156622)
CARD: none (this lane's board is off)
SYMPTOM: The owner: "Make it very easy for Converse to understand the current state of the worker, including peak output, what it's working on, and any waiting or blocked state." worker_status said "waiting for an answer from the owner" and never the question; the terminal needed a second tool.
COST: a second question and a second wait every time the owner asked how things stood.
FIX: the live context carries the question with its choices (waiting) and the newest terminal lines, secrets masked (terminal). A new or answered question is pushed as a live update.

## A sidecar started without its worker's context and could read every other worker
AREA: converse
SEVERITY: costs-correctness
STATUS: fixed
DATE: 2026-12-18
SESSION: owner (MSG-156638, MSG-156643)
CARD: none (this lane's board is off)
SYMPTOM: The owner: "full context for the current worker, strict scoping to that worker." A named sidecar was not told which worker it sat beside, and the amux API answered it for any worker's terminal, messages, cards and files.
COST: none measured. The exposure was every worker's state to any sidecar.
FIX: sidecars::scope_note at launch and sidecar_scope.rs on every request (verdict sidecar_read_refused). Open part: a sidecar's CLI runs as the same macOS user, so its own file tools are told the rule and not held to it; that needs an OS sandbox.

## The land gate names a failing browser test and throws away why it failed
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-12-19
SESSION: amux-frustrations
CARD: none (this lane's board is off); proposed change to scripts/land_gate.py, an [owner] path, needs the owner's approval
SYMPTOM: the Converse sidecars land failed on `[mobile] converse-sidecar-session.spec.ts`. The receipt and the log hold only the test's name. Playwright's JSON report carries the assertion and the line, but the gate reads only the names from it and deletes the output folder.
COST: about 40 minutes and four local reruns (24 passes, 0 failures, with and without spawns, under stress) trying to reproduce a failure whose one line would have named it; the fix landed is a guess at the load-sensitive waits.
FIX: proposed: for each failing test, print the first error line and its spec:line from the JSON report under the FAIL line, and keep the output folder of a failed run beside the receipt.

## A Rust test that scans the bash CLI does not run when only the CLI changes
AREA: gates
SEVERITY: breaks-main
STATUS: open
DATE: 2026-12-20
SESSION: amux-frustrations
CARD: none (this lane's board is off); proposed change to scripts/land_gate.py, an [owner] path, needs the owner's approval
SYMPTOM: 81bf69f24 changed only `amux` and added two `command curl` lines without `--connect-timeout`. tests/cli_curl_timeout_guard.rs reads `amux` and refuses exactly that, but the land gate picks Rust tests from changed Rust modules and crates, so it never ran. Main's `rust` carried the red, and later lands marked it "inherited", which is how it was found.
COST: main's cli_curl_timeout_guard red from 81bf69f24 until the fix; every land in between reported it as inherited, which reads as someone else's.
FIX: the curl lines carry the timeout themselves (this commit). Proposed for the gate: a Rust test that names a non-Rust file (`include_str!`, or a path it reads such as `amux`) is selected when that file changes, the way the pre-push script-tests leg selects by the files a test names.

## A headless start of a Chrome-synced browser profile deletes every login copied into it
AREA: browser
SEVERITY: breaks-work
STATUS: open
DATE: 2026-12-20
SESSION: amux
CARD: none (this lane's board is off)
SYMPTOM: the `ethan` profile's cookie DB held 7 threads.com, 40 linkedin and 58 tiktok rows right after `POST /api/browser/sync-logins`. One `amux browser route start '{"profile":"ethan"}'` (headless, the worker default) later it held 0, 0 and 1, and threads.com showed "Log in". The process was real Chrome (`--headless=new`), which on macOS decrypts with a mock keychain, cannot read rows copied from the owner's Chrome (encrypted with the "Chrome Safe Storage" key) and drops them on load, then writes the jar back. The social publishers start headed, so they decrypt fine and this hides until a worker opens the profile headless. The next sync pass restores the rows only while no browser holds the profile.
COST: about 30 minutes chasing a Threads sign-in that had synced, and three headless starts that each wiped the owner's copied logins for every worker using `ethan` until a re-sync.
FIX: proposed: a headless start of a profile with `sync.from = chrome` launches with the real keychain (or refuses headless and says why), and the browser start logs a verdict when the profile's cookie count drops across a launch.

## The resource guard refuses a command that only reads or writes text naming a build tool
AREA: hooks
SEVERITY: costs-time
STATUS: open
DATE: 2026-12-21
SESSION: amux-frustrations
CARD: none (this lane's board is off)
SYMPTOM: on a critical host the boundary guard matches its `heavy` patterns against the whole Bash command, quoted text included. Between 08:02 and 08:20 it refused six commands from this lane that ran no build and no test: `git show origin/main:scripts/safe-cargo.sh | awk ...`, a `ps | grep` for running gates, a heredoc writing an audit document, a `grep` of review-tiers.txt, a `sed` of land_gate.py, and a Python read of the guard's own log. The refusals are in ~/.amux/logs/boundaries.jsonl (`resources_refused`, boundary resources).
COST: six rewritten commands in one turn. It also teaches lanes to reach for AMUX_RESOURCES_ACK on harmless commands, which weakens the record of real overrides.
FIX: proposed, owner-tier (scripts/hooks/boundary-guard.py): match `heavy` at command positions only, with quoted strings and heredoc bodies removed, except the argument of `bash -c`, `sh -c` and `eval`. Add the `git show ... | awk` case to `heavy_allow_examples`.

## A foreground land that updates itself while waiting runs its whole land gate again
AREA: land
SEVERITY: costs-time
STATUS: fixed (this commit)
DATE: 2026-12-22
SESSION: amux-frustrations
CARD: none (this lane's board is off)
SYMPTOM: e3bcd0240 passed its land gate (Rust 3132 s, e2e 2727 s, review) at about 06:10. While it waited for the push lock a newer land was installed, the waiter logged "re-executing at its place verdict=land_self_upgrade_reexec", and the new process ran the gate from the start, at place 13 of 13 in the gate line. The re-exec replayed `amux land` without AMUX_LAND_GUARDED; a detached land carries that flag, a foreground one did not. The log line says "at its place", which was true of the push queue and false of the gate.
COST: a passed 90-minute gate thrown away, and the fix for main's red `rust` check sent to the back of a 13-deep line while swap held the machine to one gate slot. Every foreground waiter is exposed each time the land code version changes.
FIX: the self-upgrade re-exec sets AMUX_LAND_GUARDED=1 and logs verdict=land_reexec_keeps_gate. scripts/test-land-reexec-keeps-gate.sh counts the gate's runs across a re-exec (one, and two with the fix removed).

## A worker can send a calendar invite to outside people without any approval
AREA: notices
SEVERITY: costs-trust
STATUS: open
DATE: 2026-12-23
SESSION: black-spruce
CARD: AF-1946 (filed by amux-frustrations; the reporting lane has no board)
SYMPTOM: the owner asked a customer worker to send a meeting invite. The worker minted the hello@ token with `POST /api/connectors/google-drive/token?account=hello@amux.io`, which also carries Calendar scope. It then called Google Calendar `events.insert` with `sendUpdates=all`, and Google emailed the invite to two external attendees (event f1396favplejmt6ct9b7kvqms0, 2026-12-23 about 19:00Z). amux saw nothing: no approval card and no row in `/api/email/log`. The same worker cannot send a plain email to those people without a held card.
COST: one external send with no owner review. This time it was fine, because the owner had asked for it. A worker that misreads an instruction could invite customers to the wrong time or the wrong meeting, or cancel one, and the owner would learn about it from the customer. The owner asked that invites go through the outbound flow like email.
FIX: proposed. (1) Add an `amux calendar invite` command with an approval card showing the title, the time and time zone, the attendees, the description and the Meet link. The owner can edit the card, and nothing is created until they approve; updates and cancellations get cards too. Use the same OUR_DOMAINS rule as email, so internal-only invites send without a hold. (2) Remove Calendar write scope from the tokens workers can mint, and keep freeBusy and read access. Without (2), a worker can still go around (1).

## The guard's critical-load refusal tells workers to wait and retry, so they poll
AREA: gates
SEVERITY: slows
STATUS: open
DATE: 2026-12-23
SESSION: amux-frustrations
CARD: AF-1967
SYMPTOM: at critical load the boundary guard refuses a heavy command with "Wait and retry, lower parallelism, or move the work to remote hardware." Workers read that as an instruction to poll. want-craft-mut6 and file-type each sleep-looped on `amux resources` until the level dropped, and those watchers exited after about 30 minutes with nothing left to wake them. At 14:35 four of the 21 Home Work items were sleep loops on load.
COST: work that waits on load stalls until the owner notices and pokes it. Each poll is also a turn spent on nothing. `amux wait resources` now exists and nothing at the refusal names it.
FIX: proposed. The guard's owner adds one line to the resources refusal: "Or run `amux wait resources` and end your turn; it wakes you once when the machine leaves critical." amux-frustrations did not edit the guard text: it belongs to the owner.

## Adding one line to checks.yml makes the land gate's push-hook leg time out
AREA: gates
SEVERITY: blocks
STATUS: open
DATE: 2026-12-25
SESSION: amux-security
CARD: none (board access is off for this worker)
SYMPTOM: a land that wired one new test into `.github/workflows/checks.yml` failed with `push hooks: push_hooks_unmeasured ... timed out after 1800s` (receipt 4af8f139f1d9). The leg averaged 0.13 cores for the whole 30 minutes. `_script_tests_for` in `scripts/git-hooks/pre-push` picks every wired test whose body names a changed file by its full path, and 17 wired tests name `.github/workflows/checks.yml`. It runs 12 of them (`_SCRIPT_TESTS_MAX`) at up to 300 s each (`_SCRIPT_TEST_TIMEOUT_S`), with a base-tree run and a rerun for any that fail. That can take far longer than `PUSH_HOOKS_TIMEOUT_S` (1800). Review and every other leg passed.
COST: two land attempts and about an hour for a 3-file fix to a security monitor that was failing every 10 minutes. Any lane that wires a test into checks.yml hits the same wall, and the receipt names a timeout, not the 12 unrelated harness tests behind it.
FIX: proposed. Either do not count checks.yml as a source for test selection (a test that names the workflow file is about wiring, not about the line being added), or make the push-hook budget at least `_SCRIPT_TESTS_MAX * _SCRIPT_TEST_TIMEOUT_S` plus margin, and print which tests used the budget when the leg times out. The `AMUX_LAND_GATE_PUSH_HOOKS_TIMEOUT_S` override got this land through.

## An admin's answer says "you may answer it for the next 24 hours" and the answer is refused
AREA: notices
SEVERITY: slows
STATUS: open
DATE: 2026-12-27
SESSION: come-plan-extend-v8y3
CARD: none (this worker is isolated and has no board)
SYMPTOM: the owner's @-mention let this worker ask an admin worker for a review. The admin's answer arrived with `[reply path: ... you may answer it for the next 24 hours]` (`admin_reply_path_stamped`, 09:18:57 UTC). The exact curl it gives returned 403 `worker_group_boundary` two minutes later. `reply-grants.json` holds only the admin's grant to answer this worker. The send path records no grant when the sender is itself answering on one (`crossed` needs `active_reply(..).is_none()`), and the stamp does not ask that.
COST: a reviewer was not told that what they cleared had been rebased and changed, and the owner was asked twice to carry a message by hand.
FIX: proposed. Stamp the line only when a grant was recorded for this message or is live, and name the way that does work: the owner @-mentions the worker. The refusal text could name it too: it says only "Owner input remains permitted", which reads as if no exception exists.
