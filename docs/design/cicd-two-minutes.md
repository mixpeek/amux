# amux CI/CD in under two minutes

The owner, 2026-11-12: "iterate until full amux cicd is less than 2 mins make sure u exhaust all
options profiling every step metrics rollback fast checks whatever". The same ask on 2026-11-01
produced `gate.yml` (the deploy gate) and prebuilds.

Two numbers, kept apart because they have different floors:

- **Push to live**: a push to main until the server runs it. Gated by `gate` (fast checks).
- **Full verdict**: until `rust`, `checks` and `harness recovery` have all finished.

## Baseline (2026-11-12, measured)

### Push to live, Mac (195 deploys, from the push: the `gate` run's created_at)

| stage | p50 | p90 | max |
|---|---|---|---|
| total | 35 s | 222 s | 1357 s |
| `gate` workflow (queue + run) | 23 s | 137 s | 1269 s |
| builder pickup after green | 9 s | 82 s | 530 s |
| compile (Rust changes only) | 81 s | 167 s | 582 s |
| health and adoption | 4 s | 41 s | 461 s |

The builder's own `push_to_live_s` counts from the COMMIT time, which is before the land gate
ran, so it read p50 342 s for the same deploys. Measure from the push.

Tail causes, each seen in the builder log:

1. **Shell-run hold.** A deploy waits up to 900 s for an in-flight shell schedule, because a
   restart kills the run (its pipes belong to the server). 16 of 109 deploys held; 530 s and
   298 s on two of the last ten.
2. **Runner queue.** `gate` takes 20 s but queues behind rust and checks: the repo's plan runs
   20 jobs at once (peak measured: 20) and one push starts about 75.
3. **Compile.** One 46k-line crate; the deploy profile already skips LTO and builds
   incrementally. 81 s median under a load average of 28 to 77.
4. **Cooldown.** 120 s between adoptions on the Mac.

### Sandbox (Linux, 4 vCPU, 7 GB)

Gates on `checks` (median 10.7 min), waits `AMUX_RS_BUILD_COOLDOWN=1800` between adoptions, then
compiles with `AMUX_DEPLOY_JOBS=1` (over 15 min). About an hour per deploy.

### Full verdict

| workflow | median | notes |
|---|---|---|
| rust | 26.6 min | red on 12 of the last 15 pushes: scheduler-redesign.spec.ts (fixed af50045f7) |
| harness recovery | 13 min | |
| cloud image (main) | 11 min | |
| checks | 10.7 min | 1643 s of work in 30 shards; one check is 434 s |

checks' long poles: `test-land-guards.sh` 434 s (280 s of it is the land lock's cross-machine
yield, which a single machine relanding pays every time), land precheck part 5 165 s, the long
hook keepalive test 140 s. rust's: the 2.8 GB nextest archive each shard downloads (30 to 270 s),
16 e2e shards of 4 to 9 min.

**Floor for the full verdict on this plan:** one push needs about 170 runner-minutes; 20
concurrent runners make that 8.5 min even perfectly packed. Under two minutes for the full suite
needs more runners or larger ones, which costs money and is the owner's call.

## Plan

Push to live under two minutes at p90, on every host; the full suite as fast as the plan allows,
with a red full verdict rolling back what it let through.

| # | change | targets |
|---|---|---|
| 1 | shell schedule runs survive a server restart (detached, adopted on startup); drop the deploy hold | tail 1 |
| 2 | the builder runs the fast gate itself on the commit and does not wait for GitHub's queue | tail 2 |
| 3 | push_to_live measured from the push and published by the server | metrics |
| 4 | sandbox: gate on `gate`, cooldown like the Mac, more build jobs | sandbox |
| 5 | checks: no cross-machine yield for same-machine relands; split the long poles | full verdict |
| 6 | a red full verdict on a live commit rolls back (revert on main, forward deploy) | rollback |

## Results (2026-11-12, measured)

| # | status | commit | measured |
|---|---|---|---|
| 1 | in progress (subagent) | | |
| 2 | done | 375d3f20c, 2b82ca690 | b8d48aeb5 (no Rust change): local gate 35 s, push to live **49 s**. The first live run failed on launchd's PATH (no GNU `timeout`, BSD `xargs -I` limit); fixed in 2b82ca690. |
| 3 | done in the builder log | 375d3f20c | `from_push_s` on every ACTIVATION HEALTHY line, from the commit's first workflow run. Not yet published by the server. |
| 4 | done (host config, not in the repo) | | sandbox compile 3 min 53 s with 3 jobs (was 9 to 16 min with 1); cooldown 120 s (was 1800); its CI gate was OFF (`AMUX_DEPLOY_CI_GATE=0`), now on, with the local gate. |
| 5 | done | 3efdcdbd9 | the lease yields only to a waiter that announced itself; long tests split; planned longest checks shard 65 s (was 434 s). |
| 6 | not built | | Automatic revert of other lanes' commits is the human's call (ethos rule 8). A red main still files its card (SCHED-713). |

Also landed:

- **af50045f7** main was red on every push: scheduler-redesign.spec.ts still expected New to open the
  form directly.
- **b8d48aeb5** a push to main runs the e2e its diff selects (16 shards to 1 on recent commits);
  every spec runs on main's tip every two hours (rust.yml `schedule`).
- **0d5a19ab6** the deploy compile can use its own target directory (`AMUX_DEPLOY_TARGET_DIR`, set on
  the Mac): de0fc8719 waited 423 s instead of 130 s for a lane's `cargo test` lock. Lock waits log
  `deploy_build_lock_wait`.

### Where the time goes now

- **A push that changes no Rust: under a minute** to live on the Mac.
- **A push that changes Rust:** pickup about 20 s, then the compile, 106 to 150 s on this Mac at load
  25 to 36. The compile is the floor: one 46k-line crate, already incremental with no LTO. Splitting
  the crate is the remaining lever.
- **Full verdict:** bounded by runners, and shared with pull requests. On 2026-11-12 at 20:00 UTC, 47
  amux runs were queued: about 20 `contrib/gov-*` PRs, each a rust run, ahead of main's checks (one
  waited 72 min). Deploys no longer wait on that queue.

### Needs the owner

- More or larger runners (money): the only way the full suite finishes in two minutes.
- Pull request CI policy: run PR CI when a PR is ready or labelled, or merge the stacked PRs, so
  PRs stop starving main's verdicts.

## The zero-spend plan (owner, 2026-11-12: "a plan without increasing any $ spend until cicd e2e is sub 2 min")

### The target, defined

For every push to main, p90 under 120 s from the push to BOTH:

1. **Live**: every amux host this team runs (the Mac, sandbox, mixpeek-dev) serves the commit.
2. **Verified**: a per-push verdict is in: the build, the Rust tests the diff selects, and the e2e
   specs the diff selects (scripts/ci-affected.mjs), all green.

Every test still runs: the full sweep runs on main's tip every two hours (rust.yml `schedule`).
A sweep that goes red names the commits since the last green one. That is the trade for two
minutes: a regression the selector misses shows up within two hours rather than on its push.

### The resource nobody is using: mixpeek-dev

An n2d-highmem-48 already paid for: 48 vCPU, 377 GB RAM, 887 GB free disk, load about 10.
Ubuntu 24.04, glibc 2.39, the same as sandbox, so what it builds runs there.

Measured on it (2026-11-12, throwaway containers from a fresh clone, nice 10, 40 CPUs):

| step | seconds |
|---|---|
| every workspace test binary, cold | 315 |
| every workspace test binary after a one-file change | 81 |
| amux-server lib test binaries after a one-file change | 87 |
| amux-server's 4655 lib tests, 40 threads | 248 to 305, of which ONE test is 227 to 280 |
| deploy binary (`--profile deploy`), cold | 469 (stable), 321 to 396 (nightly) |
| deploy binary, FIRST rebuild after the cold build | 126 to 154 |
| deploy binary, a later one-file rebuild (warm incremental cache) | **43 to 46** |
| the same with rustc's parallel front end (nightly `-Z threads=16`) | 46: no gain |

Two findings change the plan:

- **A warm cache is the lever, not more cores.** The first rebuild after a cold build is three
  times a later one, and 40 cores do not shorten either: one 46k-line crate's front end runs on one
  thread. A builder that keeps its target directory between pushes rebuilds in about 45 s. The
  parallel front end gives nothing here, so stable stays.
- **One test is the whole tail.** `request_log::over_cap_stats_samples_the_window_while_analyze_
  truncates_and_both_report_it` inserts 260k rows to cross a 200k scan cap; every other lib test
  finishes inside 20 s on 40 threads. Its time is the inserts (five indexes each, one a JSON
  expression), not optimisation: compiling dependencies at opt-level 2 did not shorten it.

GitHub's free plan runs 20 jobs at once across the org, shared with about 20 stacked PRs today.
Moving main's per-push work off that pool is what makes two minutes reachable at no cost.

### Steps

| # | change | expected | how it is verified |
|---|---|---|---|
| Z1 | A self-hosted runner on mixpeek-dev, labelled `amux-main`, in a container per job, nice 10, capped at 24 CPUs. Used only by `push` to main and `schedule`; never by `pull_request`, so no fork can reach it. | no queue for main | a push's jobs start within 5 s (job created_at to started_at) |
| Z2 | Per-push verdict on Z1: a target directory that persists between jobs (never cold), test binaries the diff selects, nextest at 40 threads, the selected e2e specs with Playwright workers in parallel. | test build 45 to 90 s warm, tests about 20 s once Z8 lands, e2e in parallel: under 120 s | push_to_verdict in /api/pull, p90 over 50 pushes |
| Z3 | checks.yml for a push to main on Z1: 30 shards at once on 48 cores, planned longest 65 s | about 70 s | the checks run's wall time |
| Z4 | Sandbox stops compiling: Z1 builds the deploy binary from its warm directory (43 to 46 s for a one-file change; same glibc, 2.39) and sandbox installs it. Sandbox cannot build main at all today: since 393951d4a one rustc peaks at 6.8 GB against its 6.5 GB limit, at 1, 2 or 3 jobs. | sandbox live about 60-90 s after the push, from about an hour. **Retired 2026-12-06:** mixpeek-dev retires (owner, 12-06), and amux-prebuilt had already failed every build since at least 14:05Z that day (docker refused its CPU count on the smaller box), leaving sandbox on a 12-05 build. Sandbox now follows ghcr.io/mixpeek/amux:main through cloud/desktop/update.sh (image mode; cloud-image-main.yml builds it on every push, 13-18 min), so it is live about 15 min after a push. Undo: restore AMUX_REPO_DIR in its server.env and its amux-builder and amux-follow-main user timers. | push_to_live on sandbox |
| Z5 | The Mac: the gate runs locally (done), shell runs no longer hold deploys (done, 393951d4a), the compile starts at pickup (prebuild, done), the deploy compile gets its own target directory once every lane's tests unset AMUX_DEPLOY_TARGET_DIR (3283eeb11) and the builder refuses a binary under 1 MB, and runs at nice 0 if the benchmark shows it helps. | p90 compile from 284 s to under 100 s | push_to_live on the Mac (/api/pull, d461fb10a) |
| Z6 | PRs stay on GitHub's free runners. They no longer delay main, so their policy stops being urgent. | no main run waits for a PR | queue time of main's jobs |
| Z8 | The 227 s test crosses its cap with a test-only cap: the scan cap becomes a parameter the test sets to a few thousand, so the same edges are pinned at 1% of the rows. | lib tests from about 250 s to about 20 s | nextest's slowest test |
| Z9 | A check in checks.yml (scripts/ci-self-hosted-guard.py) fails when any job that can run on `amux-main` is reachable from `pull_request`, `pull_request_target` or `workflow_run`, so the runner's safety is enforced, not remembered. | none on time | a mutation that adds `pull_request` to such a workflow turns checks red |
| Z7 | Rollback stays as it is: an unhealthy build rolls back on the host (AMUX_ACTIVATION_ROLLBACK); a red verdict files the CI-red card. A revert of someone's commit stays a human call. | | |

### The Mac installs what GitHub built (2026-12-26, off until AMUX_DEPLOY_HOSTED=1)

`.github/workflows/mac-server.yml` builds every main commit that changes the server for
aarch64-apple-darwin on GitHub's own Linux machine (cargo-zigbuild, zig, no Apple SDK: the two
files in `scripts/mac-stubs` hold function names written by hand). `scripts/deploy_hosted.py`
fetches it beside the local build and the first one ready is installed.

- **Who can make the file.** Only that workflow on `refs/heads/main`. GitHub signs an
  attestation naming the repository, the workflow, the ref, the commit and the kind of machine.
  Whoever can land on main can ship code this way, exactly as they can today.
- **What the Mac checks,** with `gh attestation verify` and again in its answer: all five of
  those, for the exact commit it is deploying (or an older one that git says compiles from
  identical files). The check runs on the compressed download, before it is unpacked.
- **When it fails,** for any reason: the download is deleted, `verdict=deploy_hosted_refused`
  is logged and the local build goes on. No setting loosens the check.
- **What one run hands the next.** The cached build is attested by the same workflow and checked
  before it is unpacked, because any job on main can write a cache under any key. A pull request
  cannot write main's caches, and `workflow_run` jobs (deploy-cloud.yml, rust-flake-rerun.yml)
  get a read-only cache token from GitHub, so neither has a way in.
- **Never on a land runner.** They compile unlanded changes on volumes that persist.
- **It cannot make a deploy slower on a quiet Mac:** the local compile starts at once. On a
  strained one (load at or over 1.5 per core) it waits `AMUX_DEPLOY_HOSTED_HEADSTART_S` from
  the push, and stops waiting the moment the hosted side fails.

Each deploy logs one line: `deploy source=hosted|local build_s wait_s download_s verified=yes|no
verdict=deploy_source`.

### The Mac: the one path the plan does not yet bring under two minutes

A push that changes no Rust is live on the Mac in under a minute today (b8d48aeb5: 49 s). A push
that changes Rust is pickup (about 20 s) plus the compile, and the compile is the Mac's own:
nothing else here can build a macOS binary at no cost (a GitHub macOS runner starts cold and takes
several minutes). Measured over 114 Mac deploys: compile p50 106 s, p90 284 s, minimum 72 s.

What moves it, each measured after it lands rather than assumed:

- **Lock contention.** de0fc8719 compiled for 423 s against a usual 130 s, behind a lane's `cargo
  test` holding the shared target directory; the builder now logs `deploy_build_lock_wait`. A deploy
  directory of its own (Z5) removes it once every lane runs tests that unset
  AMUX_DEPLOY_TARGET_DIR (3283eeb11), and the builder refuses to install a binary under 1 MB.
- **Load.** The Mac runs at load 25 to 95 on 28 cores and the deploy compile runs at nice 10. One
  sample at nice 10 under load 94: 129 s for a first rebuild after a copy. The nice 0 comparison was
  stopped because it would have taken CPU from the fleet at load 94; it is to be run when the Mac is
  quiet, from the builder's own log (compile time by `nice=` in its settings line).
- **The crate.** The floor under any load is the single-threaded front end of amux-server (43 to
  46 s on mixpeek-dev for a one-file change). Splitting the crate would lower it for every host and
  every test build; it is the largest change in this plan and is left for after Z1 to Z9.

Expected after Z5: p50 about 90 s, p90 about 150 s from the push. **The Mac's Rust path is the
remaining gap to two minutes at p90**, and this plan says so rather than counting it as done.

### Risks

- **A public repo with a self-hosted runner.** GitHub warns because a fork's pull request could run
  code on it. Z1 takes only push and schedule events, which only people with write access cause;
  `pull_request` workflows keep `runs-on: ubuntu-latest`, and Z9 fails checks if that ever changes.
  The runner is registered to this repository only, runs as its own unprivileged user, starts a
  fresh container for each job (`--ephemeral` registration, so a job cannot leave anything for the
  next), and holds no credentials beyond the job's own GITHUB_TOKEN.
- **mixpeek-dev is Mixpeek's dev box.** The cap (24 of 48 CPUs, nice 10) keeps its workers
  responsive; the benchmark ran at load 11 to 13 with no effect on them that the box reported.
- **Selection misses a regression.** The two-hourly sweep is the backstop; the land gate also runs
  the selected tests before each push.

## Built and measured (2026-11-13)

What landed after the plan, and what each measured on real pushes (from_push_s, the push to the
server reporting the commit). `GET /api/pull` publishes it as `push_to_live`, with the deploys that
needed a new binary under `built`.

| change | commit | effect |
|---|---|---|
| sandbox installs a binary mixpeek-dev built (Z4) | fb58627c0 | the sandbox deploys Rust commits again (its own compile is OOM-killed) |
| a local gate pass is cached as the verdict; sandbox builder every 15 s | d665e521f | no-Rust commits: sandbox 32 to 84 s |
| `lto = "off"` in the deploy profile | d5dc04716 | a real one-function rebuild 173/81 s -> 63/63 s |
| received binary starts the builder; publisher reuses unchanged binaries | 4aaec163c, 2ad7a78b7 | |
| the Mac compiles alongside its local gate; 30 s gate budget | 55aeaa533 | 73c7a9f32 651 s -> 13b436e0b 171 s |
| publisher drops a build a newer commit supersedes in its first minute | b8929c66a | b96fac4ef waited ~4 min behind an older build |

Profile of a full amux-server compile (nightly -Z time-passes, deploy profile, lto off not yet):
166 s, of which type check 4 s and macro expansion 10 s; LLVM is the rest (IR 65 s, passes 59 s,
ThinLTO 59 s). So splitting the crate helps through codegen, not the front end.

Rebuild of a real one-function change on mixpeek-dev, lto off, 24 CPUs at nice 19, load ~30:

| opt-level | first | again |
|---|---|---|
| 3 (kept) | 105 s | 52 s |
| 2 | 59 s | 52 s |
| 1 | 66 s | 65 s |

Lowering it buys nothing; nightly `-Z threads` bought nothing either (46 vs 43 s).

### Where it stands

| commit kind | sandbox | Mac |
|---|---|---|
| no compile input changed | 32 to 84 s | 52 to 124 s |
| Rust change | 121 to 358 s measured; ~70 to 125 s when mixpeek-dev is at load ~30 | 171 to 251 s with the early prebuild, 651 s before it |

The Rust path is now the compile on a shared, loaded machine: the Mac runs the fleet at load 40 to
115, mixpeek-dev runs Mixpeek at load 20 to 120. The no-spend levers are spent. What would move it
further needs the owner: a quieter or dedicated build machine (an Apple Silicon one for the Macs

## Built and measured (2026-11-13)

What landed after the plan, and what each measured on real pushes (from_push_s, the push to the
server reporting the commit). `GET /api/pull` publishes it as `push_to_live`, with the deploys that
needed a new binary under `built`.

| change | commit | effect |
|---|---|---|
| sandbox installs a binary mixpeek-dev built (Z4) | fb58627c0 | the sandbox deploys Rust commits again (its own compile is OOM-killed) |
| a local gate pass is cached as the verdict; sandbox builder every 15 s | d665e521f | no-Rust commits: sandbox 32 to 84 s |
| `lto = "off"` in the deploy profile | d5dc04716 | a real one-function rebuild 173/81 s -> 63/63 s |
| received binary starts the builder; publisher reuses unchanged binaries | 4aaec163c, 2ad7a78b7 | |
| the Mac compiles alongside its local gate; 30 s gate budget | 55aeaa533 | 73c7a9f32 651 s -> 13b436e0b 171 s |
| publisher drops a build a newer commit supersedes in its first minute | b8929c66a | b96fac4ef waited about 4 min behind an older build |

Profile of a full amux-server compile (nightly -Z time-passes, deploy profile, before lto off):
166 s, of which type check 4 s and macro expansion 10 s; LLVM is the rest (IR 65 s, passes 59 s,
ThinLTO 59 s). Splitting the crate would help through codegen, not the front end.

Rebuild of a real one-function change on mixpeek-dev, lto off, 24 CPUs at nice 19, load about 30:

| opt-level | first | again |
|---|---|---|
| 3 (kept) | 105 s | 52 s |
| 2 | 59 s | 52 s |
| 1 | 66 s | 65 s |

Lowering it buys nothing; nightly `-Z threads` bought nothing either (46 against 43 s).

### Where it stands

| commit kind | sandbox | Mac |
|---|---|---|
| no compile input changed | 32 to 84 s | 52 to 124 s |
| Rust change | 121 to 358 s measured; about 70 to 125 s when mixpeek-dev is at load about 30 | 171 to 251 s with the early prebuild, 651 s before it |

The Rust path is now the compile on a shared, loaded machine: the Mac runs the fleet at load 40 to
115, mixpeek-dev runs Mixpeek at load 20 to 120. The no-spend levers are spent. What would move it
further needs the owner: a quieter or dedicated build machine (an Apple Silicon one for the Mac
binary), or splitting amux-server into crates so a change recompiles less.

## 2026-12-13 audit: land gate p50 2202 s, p90 5456 s

`scripts/cicd-audit.py` over 61 lands in 24 h: the land gate p50 is 2202 s (6 under 120 s), and
the slowest leg is `rust` (p50 2417 s). The tests are not the cost: receipt 8ae62f10 spent 37 s in
nextest and 2418 s in the leg, so about 98 percent of it is compiling and waiting on a shared
target directory under load (the Mac sits at load 15 to 20, memory "strained"). A second cost sits
before any leg: the load wait.

Measured from the 26 receipts that ran loaded (all of `receipts/`): every one waited the full
1200 s and then ran anyway, 31380 s in total, and 13 of them were "strained" by memory
while load per core was under 2.0 (7 more were critical). The 20 waits that cleared after more
than 300 s did so at a median of about 700 s, so a longer wait never made a gate faster than running.

Change: `AMUX_LAND_GATE_LOAD_WAIT_S` defaults to 300 s, not 1200 s.

| | before | after (projected from the receipts) |
|---|---|---|
| wait of a gate that runs anyway | 1200 s | 300 s |
| total waiting of those 26 | 31380 s | 7800 s |

The after column is a projection, not a measurement; the next audit after this lands reports the
real `legs_p50_s.load_wait` and the p90 land gate. The compile itself stays open: one shared
target directory serialises every lane's cargo, and a quieter or dedicated build host is the
owner's call (money).

### 2026-12-13, second audit: the rust leg was under-reported

The audit again names `rust` slowest (p50 2148 s, e2e 752 s). The legs run beside each other
(`legs_wall_s` is the longest, not the sum), and the receipts disagree with it. Three lands from
today's log, in seconds:

| land | `legs_wall_s` | leg `secs` in the receipt (rust / e2e / review) |
|---|---|---|
| 17:41 amux-frustrations | 4214 | 2829 / 1209 / 134 |
| 17:52 amux | 3809 | 1852 / 97 / 425 |
| 17:26 amux | 1439 | 296 / 1019 / 242 |

In the second row nothing in the receipt accounts for the wall clock: the longest leg is 1852 s and
the gate waited 3809 s. The likely gap is the Rust leg's lib-harness prebuild
(`prebuild_lib_harnesses`, one `cargo test --no-run -p <crate> --lib` per package, run before the
nextest build of the whole workspace): `nextest()` started its timer after it, so the receipt's
`rust.secs` and the audit's `slowest_land_leg` left it out. The next receipts will confirm or
refute this. The 17:41 and 17:52 lands also logged a memory-stop retry at half the build jobs.

Nextest's own `Summary [..s]` on recent receipts is 18 to 78 s: nearly all of every Rust leg is
build and wait, none of it test time.

Change: the leg's timer starts before the prebuild, and a prebuild of 5 s or more logs
`verdict=rust_prebuild_secs prebuild_s=N`. This fixes the measurement, not the speed; it makes the
next audit's rust number the real one and names the prebuild's share, which is the cost to attack
next (candidates: skip the prebuild when memory is `ok`, or build lib and integration binaries in
one invocation on a host with headroom). No before-and-after speed claim is made for this change.

The 12-13 load-wait cut (1200 s to 300 s, e38496958) has not fired since it landed: the 13 gates
after it all saw load `ok`, waited 0 to 3 s, so it has no after number yet.

### 2026-12-14, third audit: the measurement fix confirmed, the prebuild is the next cost

After 1d97e1b80 the receipts agree with the gate's wall clock. Lands on 12-13 after it, in seconds:

| land | `legs_wall_s` | rust `secs` | `prebuild_s` | nextest run |
|---|---|---|---|---|
| 18:59 | 764 | 765 | 345 | 21 |
| 19:30 | 724 | 725 | 333 | 16 |
| 22:32 | 853 | 853 | 436 | 23 |
| 22:51 | 799 | 741 | 195 | 23 |

Before it (17:52 land): wall 3809, longest recorded leg 1852. So the earlier reading was right:
the unrecorded time was build time, now inside the rust leg. The audit's rust p50 moved from 2148 s
to 970 s over its window because the window now holds lands without the memory-stop retry; the
change itself did not speed anything up.

What the leg is, on a typical land: 195 to 436 s lib-harness prebuild (a single rustc process,
one thread of work, the other cores idle), the rest the workspace test build, and 16 to 23 s of
tests. Dropping the prebuild when memory is `ok` is the obvious lever and I did not land it:
`amux resources` reads 93 percent memory used and swap 5.9 of 7.0 GB at the same time as level
`ok`, and the prebuild exists because two amux-server rustc processes in parallel reached 19 GB
(RCA 20261213-001140). A parallel build that trips the cargo memory cap costs a halved-jobs rerun
(51 in 7 days), which is slower than the prebuild it saves. It needs a measurement on a quiet host first.

### Needs the owner (no new spend)

mixpeek-dev (48 vCPU, 377 GB, already paid, section above) built this crate's warm incremental
test binaries in 81 to 87 s and ran amux-server's lib tests in 250 to 300 s. Running the Rust leg
of the land gate there, rather than on this Mac at 93 percent memory, would take the leg from
725 to 853 s to roughly 100 to 300 s by those numbers, and removes the memory stops. It means the
gate ships the composed tree to another machine, which crosses the Mac-only boundary of the gate
today. Is that move approved?

### 2026-12-14, fourth audit: the gate linked 127 integration binaries to run 5 to 32

Audit: land gate p50 997 s, p90 3451 s over 35 lands (2 under 120 s); slowest leg `rust`, p50 765 s.
`rust_filter` has picked which amux-server integration binaries RUN since 12-12, but the first pass
still built with `nextest run --workspace`, which compiles and links every one of them. The 00:40
build on 12-14 wrote 127 integration executables, 28.4 GB (224 MB each), finishing over a 45 s span
at the end of a 427 s leg whose filter named 5.

Change: the first pass builds `-p <changed crates> --lib --bins --test <each binary the filter can
run>` (`filter_scope`), and keeps `--workspace` for any clause or target name it cannot read. The
lib-harness prebuild stays. Dependency features are identical for these selections (`cargo tree`,
392 to 405 packages, no difference), and nextest accepts `!binary(=x)` for a binary it did not build.

| integration binaries built per Rust land | before | after |
|---|---|---|
| filters of the last receipts | 127 | 5 to 32 |
| executables written | 28.4 GB | about 1.1 to 7.2 GB (at 224 MB each) |

The wall-clock gain is not measured yet. The 45 s link span is the visible part; compile time of the
skipped test crates comes on top. The next audit's `legs_p50_s.rust` and the receipts give the after
number; `verdict=rust_build_scoped` in the gate log shows the new path ran.

### 2026-12-14, fifth audit: the gate waits on cargo's directory lock, behind every lane

Audit: land gate p50 640 s, p90 2039 s over 40 lands; slowest leg `rust`, p50 741 s. Two Rust lands
since the scoped build (4fe1e5990) ran it (`rust_build_scoped` in the log), so that change is live.
The audit also shows the other cost, and it is not compile time:

- 10:25 the gate logged `rust_prebuild_secs prebuild_s=3492`: 58 minutes for one
  lib-harness prebuild of amux-server.
- At 12:33 the gate's own prebuild of amux-dashboard (pid 21297) had run 20 minutes with no compile
  child, beside four lane `safe-cargo.sh clippy --workspace` wrappers that had waited 4, 31, 32
  and 46 minutes and one 128 minutes. All of them, and the gate, build in
  `~/.amux/rust-build-target`, and cargo lets one build hold a target directory's lock at a time.
  The gate queues behind whichever lane's clippy or test run holds it, and the lock is not FIFO.
- The host is `critical` for most of the day (load 63 to 94 on 28 cores, memory 99 percent), so
  the load wait (now 300 s) ends in `load_ran_anyway` on 14 of 15 gates since 03:00 and buys nothing
  there either; only one gate cleared after waiting (214 s).

Change: the gate builds in its own `~/.amux/land-gate-target` (`LAND_GATE_TARGET`;
`AMUX_LAND_GATE_TARGET` still overrides). It is seeded with an APFS clone of the shared directory
(`cp -c -R`, 37 s, about 3 GB of free space until the two diverge), so there is no cold build. The
e2e leg's server build uses the same directory.

| | before | after |
|---|---|---|
| lock waiters per gate build | every lane's clippy, test and check | other gates only (at most 2) |
| prebuild observed | 195 to 436 s typical, 3492 s worst (10:25) | not measured yet |

The after is not measured: no Rust land has run since this change. The next audit's `rust` p50 and
the log's `rust_prebuild_secs` give it. Cost to watch: two target directories hold about 46 GB each
once they diverge, against 147 GB free.

## GitHub queue, 2026-12-23

Owner request MSG-164523: apply a list of CI speed practices where they pay off here. Measured
over the last 12 `checks` runs, 12 `rust` runs and 30 `gate` runs before the change.

| finding | measured |
|---|---|
| `checks` had no concurrency group | 29 runs queued, 569 jobs waiting, on a plan that runs 20 |
| the 20 s `gate` job waited behind them | queue p50 15 s, p95 785 s; one waited 46 min |
| one `checks` step chained 20 scripts | 619 s, the floor of the whole workflow at any shard count |
| shard timings were from November | the plan believed 1,176 s of work; it was 3,150 s |
| a red shellcheck step skipped the six smoke tests after it | 12 of 12 runs |
| doctests on every Rust push | 255 to 357 s to run 0 tests |
| the selector's own test ran in no workflow | 3 of its 23 tests were red |

Cancelling the 17 superseded runs that had not started cleared 14 of 15 waiting `gate` runs in
about four minutes, which is the effect the concurrency group makes permanent.

| `checks` | before | after (runs 51433935245, 51441616176) |
|---|---|---|
| jobs per run | 31 | 14 |
| longest job | 639 s | 327 s |
| runner time per run | 63 min | 58 min |

The after runs were on a branch, before landing.

**On main.** The change landed as 0b9437038 at 11:49 UTC on 2026-12-24.

| on main | 24 h before | last 3 runs before | first 2 runs after |
|---|---|---|---|
| `checks`, push to verdict | p50 77 min, p95 150 min (82 runs) | 13.6 to 17.5 min | 5.6 and 6.0 min |
| `checks`, wait for a first runner | p50 31 min, p95 69 min (99 runs) | not split out | 7 s |
| `checks`, runner time | not split out | 66 to 69 min | 58 and 62 min |
| `gate`, push to verdict | p50 13 min, p95 45 min (latest 99 runs) | 25 to 89 s | 37 and 53 s |

Two runs is a small sample, on a quiet morning: the backlog had drained before the change landed,
so the middle column is the fair comparison for run time. The concurrency group is for the busy
hours, and those have not been measured yet. Main now holds at most one `checks` run going and one
waiting, apart from reruns.

**Next, by size:**

1. On a critical host the land gate asks CI for its Rust verdict. By 23:20 on 2026-12-23,
   `~/.amux/logs/land-gate.log` held 23 of those: 17 ended with no verdict in the hour allowed,
   6 failed, none passed. The run waits for runners several times over (one waited 28 minutes to
   start, 14 for a builder and 37 for its first test shard), and `test` is red on main, which the CI
   path cannot tell from the change's own failure. The local path can: it calls that inherited.
2. "a land through the merge queue (2/2)" is 247 s and is now the longest check. Splitting it lowers
   the floor; adding shards does not.
3. `test-build` is 1,374 s at p50 when the Rust inputs changed, then each test shard downloads the
   archive for 180 to 220 s.

The pre-commit hook's workspace cargo check was first on this list (one commit waited over four
hours). a9134f87c fixed it: on a critical host that check is left to the land gate and CI.

After adding or splitting a check, run `python3 scripts/ci-checks.py refresh` once main is green.

## 2026-12-24, seventh audit: load wait 300 s to 60 s, and Rust off the Mac

Audit: land gate p50 4549 s, p90 11126 s over 98 runs; slowest legs rust 3657 s, pool 1472 s,
push_hooks 431 s, load_wait 300 s; push to live p50 106 s.

**Load wait.** Over the last 24 h of `land_gate verdict=` lines in `~/.amux/logs/land-gate.log`:
50 gates went to the CI line, 36 waited the full 300 s and ran anyway (`load_ran_anyway`), 9 found
the host under the limit (`load_ok`), 6 skipped. The 36 waits are 10800 s that changed nothing,
since the host sits at 3 to 4.7 load per core all day against a 2.0 limit. The default goes to 60 s
(`AMUX_LAND_GATE_LOAD_WAIT_S` still overrides it). Expected after: the load_wait leg reads 60 s at
p50 and each loaded gate is about 240 s shorter. The sixth audit's commit for the same change
(0c165ecc0) never reached main; this one replaces it.

**Rust, the slowest leg.** The owner moved land checks from the Hetzner pool (one 8-core box, 27
min p50 a check, 19 of 39 failed) to Mixpeek's GKE runners (MSG-165468), so CI work there speeds
both repositories. amux side: `scripts/land-runner/Dockerfile` and `land-runner-image.yml`; Mixpeek
side: set `amux-land` in `ci/runner/gke/render.py` on a second `ci-eph-spot` node (c3d-standard-16
spot, about 0.17 USD an hour while a check runs). mixpeek-dev, which earlier sections name, was
deleted around 12-07 and is no longer an option. Before and after numbers for the pool leg go here
once real checks have run on it.

**The land queue (owner, 12:43: "Make sure this worker is responsible for optimizing cicd").** At
12:41 local, 14 lands waited on gate slots. `land-gate-light` has one slot, and its holder had sat
there since 11:53 at 0% CPU with 9 lands behind it; the holder before it held it 3690 s. Both were
light gates (their changes compile nothing) whose tests went to CI, so each waited on GitHub for up to
`CI_RUST_WAIT_S` while it kept the only light slot. Three fixes:

- While a gate waits on CI it leaves `ci-wait-<ref>` in its slot (`slot_ci_wait`, logged
  `verdict=land_gate_slot_ci_wait`). The light line doesn't count that slot as busy and opens one
  more beside it (at most `AMUX_LAND_GATE_CI_WAIT_EXTRA_MAX`, 4 then, 24 since 12-25), so local work stays one light gate
  at a time and a CI wait never blocks the line. `test-land-gate-slots.sh` checks both sides.
- A CI run that completed without the awaited job ends the wait at once
  (`run_ended_without_job`). Of the last 36 offloads, 20 read `no_conclusion` after 3635 to 5889 s.
- The shared CI poller drops refs whose gate has died (`dropped_dead=` on `verdict=land_ci_poll`).
  At 12:45 it was re-reading 14 refs, one for a run cancelled 15 h before.

Before: the light slot held 3690 s and 50+ min by gates waiting on CI. After: to be measured on the
next audit, from `land_gate_slot_wait` lines in the light line.

## 2026-12-24, eighth audit (23:30Z): the before numbers for today's queue fixes

Audit over the last 24 h: land gate p50 5270 s, p90 12804 s over 100 runs (43 passed, 4 under
120 s); slowest legs rust 3695 s, pool 1588 s, push_hooks 321 s, load_wait 300 s; push to live
p50 101 s, p90 414 s over 50 deploys. Almost every gate in that window started before these
went live (f7d0b3064, about 22:15Z), so this is the BEFORE:

- rust 3695 s. The CI offload's run fans out to about 25 jobs on GitHub-hosted runners; with
  7 gates in the ci line, a job queued 500 to 1600 s before a 230 to 400 s run, so a run took
  70 to 90 min, past CI_RUST_WAIT_S, and ended no_conclusion. 20 of 36 offloads read
  no_conclusion only after 3635 to 5889 s. Fix: a completed run without the job ends the wait
  at once (run_ended_without_job). Main was also red on five tests from 18:00Z (fixed
  0a87ebdcc, 4cfe1e048, 4c3bf961c, ad124d791), and every offloaded land failed on them.
- pool 1588 s, and the queue behind it. One runner, and a round batched only requests on one
  base: 14 requests on 11 bases ran one 17 to 31 min check each, about 5 h. Fix: a round
  stacks every request whose base main has moved past onto the newest base (f7d0b3064).
  First cross-base round: 10 of 13 requests in one check (run 51682186014).
- Slots held while waiting. A gate waiting on CI or the pool held a light or ci slot at 0% CPU
  (the light slot 3690 s and 50+ min; two ci slots 3 h and 3.5 h). Fix: the gate marks its
  slot while it waits and the line opens one more beside it, at most 4 (d3c079b9c, 48a5cad39,
  f7d0b3064).
- load_wait 300 s: the 60 s budget (18bee2caa) reached only gates started after it went live.
- Capacity: the GKE amux-land set (Mixpeek 77e285338a3) installed at 22:14Z and was removed at
  22:58Z, because it took a job while its node could not start (ci-eph-spot's live max is
  still 1 until Mixpeek's 02:00Z release applies 2). SCHED-5798 reinstalls it then.

AFTER: the next audit, from gates started after 22:15Z. Expect load_wait near 60 s, no
ci-line slot held through a pool wait, and pool rounds deciding several lands each.

## 2026-12-25, ninth audit (09:20Z): the pool's red rounds searched on one runner

Audit over the last 24 h: land gate p50 6041 s, p90 24192 s over 74 runs (39 passed, 3 under
120 s); slowest legs rust 2981 s, pool 1818 s, load_wait 300 s, push_hooks 211 s; push to live
p50 279 s, p90 764 s over 50 deploys. This is the AFTER for the eighth audit's fixes, and the
gates measured in it mostly started before them:

- rust 3695 s to 2981 s. Every rust leg with a time is the per-gate rust.yml offload (14 of
  25) or a local run under critical load (6); a gate that goes through the pool reads
  rust_skipped and adds nothing. The leg is the slowest one only because the pool's legs are
  not counted under it.
- pool 1588 s to 1818 s per check, and the queue is the real cost: a gate's p50 is 6041 s
  against 1818 s for the check it waits for. The cross-base batching worked (rounds of 9, 9,
  11 and 10 lands), but each round was red and searched one probe at a time: probes=5 for
  every round of 9 to 11 since 00:10Z, 25 to 30 min each, about 2.5 h a round, deciding 2,
  4 and 2 lands. The GKE runner (back since 01:00Z, maxRunners 1) sat idle through every
  search, because a round never had more than one check out.

Fix: a red round's search runs one probe per runner at once (AMUX_LAND_GATE_POOL_PARALLEL,
default 2). The first wave checks the tip and a split point together; each later wave
checks two split points, so the search is base 3 instead of base 2. A green tip still clears
the whole stack, whatever the split point read. Each round logs `waves=` and `parallel=`.
For a red round of 9 to 11 lands that is 3 waves where it was 5 probes: about 90 min a
round instead of 150. A green round is unchanged, apart from one extra check on the second
runner.

AFTER: the next audit, from `land_pool_round ... waves=` lines. Expect waves at most 3 for a
red round of 12, and the gate p50 to fall with the queue.

Landing that fix showed a second cost: the push checks' script tests block on one failed
run. The change was refused three times, each by a different slow test cut under load
(test-land-gate-turn-clock.py, then test-land-gate-slots.sh at rc=124), each green when run
again on the same commit; each refusal cost a 15 min gate. Fix: a script test that fails on
the pushed commit is run once more before it blocks, and one that passes then is named
(`verdict=script_tests_flaky`) and does not block, as the gate already does for Rust and e2e.

## 2026-12-25, the owner's P0: one check per land, on the next free runner

BEFORE (measured 16:00Z, 12-25): 22 lands in 34 shells (each detached land has a wrapper and a
child, so a process count reads about double, 57 `amux land` shells and 17 gates), 11 of 11 ci slots
held, 6 waiting, 15 pool requests of which 5 belonged to dead gates, and one runner working. Every
held slot had a live owner: nothing was orphaned. The eleven were all waiting on one batch round.

- **The batch round was the queue.** One lock covered a whole round, and a red round bisects at about
  25 min a probe: 45 checks decided 39 lands in 24 h. Over 36 h, 14 of 50 lands were red (0.28). At
  that rate the expected checks per land are 1.0 alone, 0.88 for a batch of 2, 1.23 for a batch of 10;
  batching ten only pays under about 0.1. So each land now has its own check. It starts when one of
  AMUX_LAND_GATE_POOL_RUNNERS (4) is free, oldest first; the lock covers the choice alone; a claim
  names a pid, so a dead gate's runner is reclaimed at the next choice and its cloud run cancelled.
- **The runner quota.** The ci-runners namespace admitted 16 CPU and each runner asks 8, so of two GKE
  sets one could run, from the Hetzner removal (15:00Z) to 16:19Z. Raised to 46 CPU (Mixpeek
  2e03cd84086), and a check now fails when a set is added that the quota cannot admit.
- **Waiting gates and slots.** A gate that waits on a runner opens a slot beside itself, up to 24.

Signals: `land_pool_one id= result= waited_s= secs=`, `land_pool_claim_reclaimed`,
`land_pool_run_cancelled`.

## 2026-12-26: what the 20 hosted jobs are spent on

The last 1,000 runs, 12-25 17:07Z to 12-26 09:56Z (16.8 h), jobs on GitHub's Linux machines only:
15,528 job minutes, 15.4 machines busy on average, 18 or more of them 57% of the time. `gate` waited
221 s at p50 and 818 s at p90.

| who | job minutes | of it in cancelled runs |
|---|---|---|
| rust.yml on branches and pull requests (gates' offloads, trials) | 5,582 | 2,225 |
| rust.yml on main, 16 runs that started | 2,951 | 0 |
| checks.yml on main, 28 runs that started | 1,964 | 0 |
| land-runner-image.yml on branches (trials) | 1,867 | 27 |
| everything else | 3,164 | 158 |

Main's cancelled runs (69 of rust, 52 of checks) never started, so they cost nothing: each was the one
waiting, replaced by a newer push. A gap between main's runs would save little. What main does take is
width: a rust or checks run asks for up to 16 machines at once.

So the shards of a run now start 4 at a time (rust) and 7 at a time (checks). Every shard still runs, and
no job or workflow name changes. ESTIMATE, from replaying those 16.8 h of jobs through 20 slots
(the replay says 92 s for the wait at p50 as it ran):

| replayed | a land's jobs start within 45 s | checks, push to verdict p50 | rust, push to verdict p50 |
|---|---|---|---|
| as it ran | 46% | 24 min | 61 min |
| these limits | 59% | 21 min | 75 min |
| these limits, without the trials and the gates' rust.yml offloads | 86% | 14 min | 61 min |

A rust verdict every 30 minutes is out of reach at any width: its build job alone took 23 min at p50 (6 to 55).

## Metrics

`scripts/cicd-audit.py` (every six hours, SCHED-4557) writes `~/.amux/cicd-audit/latest.json`. Its
`metrics` object has one entry per figure, all of one shape:

| Field | Meaning |
|---|---|
| `label`, `unit`, `definition`, `source` | what it is, `s`, `ratio`, `per_hour`, `count` or `usd`, and the records it is read from |
| `measured`, `why_unmeasured` | false with a reason when the source was gone or gave no number |
| `n_considered`, `n` | records in the window, and how many gave a number |
| `p50`, `p90`, `p95`, `max` | for a distribution; null when unmeasured, so a 0 is always a measured 0 |
| `value`, `count` | for a rate or a total; null when unmeasured |
| `estimate` | true when the figure is derived from something near it instead of recorded |
| `baseline` | the previous 7 days: `value`, `n`, and `covers_days`, since some logs are younger than that |
| `regression` | `verdict`, `ratio`, `why` and the `threshold` in words |

**The verdict.** The window's p50 (or value) against the previous 7 days, the window left out.
`regressed` needs 1.25x or more, `improved` 0.80x or less, and both an absolute gap (10 s, 0.05 of a
ratio, 0.25 an hour, 0.05 USD) and 5 records on each side. For lands per hour and the pass rate the
directions swap. `improved` also needs half the records to have given a number. Anything short of
that is `unmeasured` with a reason. Utilization, arrivals and batch size are `not_judged`.

| Metrics | What they answer |
|---|---|
| `land_to_live` | the headline: start of the `amux land` that landed a commit to the first healthy build containing it, joined per commit through git ancestry |
| `gate_to_live` | the same from the gate's start, for `git push` lands too (needs the pre-push line below) |
| `land_total`, `main_to_live` | its two halves |
| `line_wait.*` | the wait in each gate line, the runner pool, main's lease and main's local queue |
| `gate`, `gate_unattributed` | a gate's own seconds, and the part no leg accounts for (legs overlap, so a lower bound) |
| `run_queue`, `runner_provisioning`, `run_time`, `runner_utilization` | land.yml, from one GitHub call kept 10 minutes |
| `pool_batch`, `pool_probes`, `pool_round_red_rate`, `pool_check_red_rate` | the pool's rounds |
| `leg.*`, `rust_test`, `rust_build` | each leg, on the pool or here; `rust_build` is the rust leg minus nextest's Summary time |
| `retry_rate`, `duplicate_land_rate`, `resubmit_rate`, `cancel_rate`, `gone_rate`, `gate_pass_rate` | work done more than once, or thrown away |
| `arrivals_per_hour`, `landed_per_hour` | gates in, lands out |
| `deploy.*` | the builder's stages |
| `runner_cost_per_land`, `review_cost_per_land` | estimates: 0.17 USD per runner hour, and the review's list price |

`holders` names who is in each line now, with worker, stage, age and last progress.
`end_to_end_p50_s_estimate` is the old headline, land gate p50 plus push to live p50: two medians
of two populations with no line wait in either. It stays for comparison.

**What the first run corrected.** The `rust` leg was named slowest because only gates that skipped
the runner pool had one. Legs are now ranked by total time, a pool gate's legs count under their own
names, and `unattributed` leads: 620206 s of the day's gate time, against 70438 s for rust.

**What it cannot see yet.** Most commits reach main by `git push` after a gate, so they have no
`amux land` start: 129 of 153 on 12-25. A pool check's verdict carries no nextest summary, so
compile and test seconds are split for 8 of 25 rust legs. A gate's slot wait is printed to its
terminal and never logged, so the line waits are derived, from landed changes only.
