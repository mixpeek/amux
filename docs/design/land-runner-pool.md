# A runner pool for land checks

Owner, 2026-12-23 (MSG-164549): set up a dedicated CI runner pool so `amux land` stops running
its tests on the Mac. The owner approved the spend
the same day (MSG-164564). `amux-cloud` owns the pool and its workflow. `amux-frustrations`
owns the land side: hand-off, batching, bisecting, revert on red, waking the worker.

## Measured (7 days to 2026-12-23, `~/.amux/land-gate/receipts`)

| what | value |
|---|---|
| gate receipts | 363, about 52 a day (busiest day 69) |
| most gates overlapping | 5 |
| whole gate | p50 22 min, p90 90 min |
| Rust leg | p50 34 min, p90 93 min, 25 hours a day in total |
| e2e leg | p50 8 min, p90 33 min |
| review leg | p50 3 min, p90 10 min |
| first job of a manual `rust` run on GitHub's free runners, two runs today | waited 21 and 30 min to start |

These are times on a Mac at a load average near 115. `docs/design/cicd-two-minutes.md` measured
the same work on a warm 48 vCPU Linux box: 81 s to rebuild every test binary after a one-file
change. Warm target directories are what make the pool fast.

## The machine and its cost

One Hetzner `ccx33` in Helsinki, `amux-land-1`: 8 dedicated vCPU, 32 GB, 240 GB, **$138 a month**
before tax. It runs one check at a time.

**The cost is fixed** (owner, 2026-12-23: "the cost should be fixed not unbound"). Hetzner bills by
the hour up to that monthly price, nothing scales by itself, and the pool is capped at one machine
(`MAX_MACHINES` in `scripts/land-runner/provision.py`). When lands outnumber the slot, they wait.
GitHub charges nothing for these runs.

- **Bigger needs a limit raise.** Hetzner refused a `ccx43` (16 dedicated vCPU, 64 GB, $276) and a
  `cpx62` (16 shared vCPU, $130): the account is at its core limits. Shared cores are left alone
  because amux cloud's customer servers use them.
- **Why not Google Cloud.** The owner's rule of 2026-11-18 allows one Google machine outside
  Mixpeek's plane files, and the deny policy `one-box-vm-create` enforces it.
- **Memory sets the slot count.** One `rustc` on `amux-server` peaks at 6.8 GB and a check can run
  two, so allow about 16 GB a slot.

`provision.py up` creates or updates the machine, `status` shows its price and runners, `down`
deletes it and stops the bill. `up` and `down` need the owner's go (`--approved MSG-N`).

## Security: the repository is public

- `land.yml` is triggered by `workflow_dispatch` alone, which takes write access to the repository.
  `scripts/ci-self-hosted-guard.py` fails CI if a pull request can reach a self-hosted job.
- That guard reads the workflows on main. A fork's pull request runs the fork's own workflow files,
  and one of those could name our label, so the runner refuses for itself: `job-started.sh` runs
  before every job and ends any that is not a dispatched `land.yml`.
- The machine takes SSH from the amux Mac's address only, has no route to Mixpeek's network, and
  holds no cloud credential.
- The pool answers and never pushes. Its token is read-only. The merge service pushes, which also
  starts `gate.yml`; a push made with a workflow's own token would not, and nothing would deploy.
- The gate and its driver are read from the base commit, so a change cannot edit its own judge.
- Each slot is its own Linux user with no sudo. A slot is reused between checks to stay warm, so a
  change a worker lands could leave something behind in that slot. That is the price of a warm build.
- Runners register once with a one-hour registration token, removed from the machine afterwards.

## What runs where

| check | where |
|---|---|
| Rust, e2e, script checks, push hooks | the pool, by `land_gate.py --no-review` |
| Review | the caller, on the Mac: model calls, light on CPU, and it needs a Claude login that must not sit on a runner |
| Recorder and other Mac app tests | a GitHub-hosted Mac runner |
| Changes to `[owner]` paths | the caller's local gate; the approval lives on the owner's server |

## The hand-off

1. The caller composes the change on `origin/main`, reviews it, and pushes it to
   `refs/heads/land-ci/<id>`.
2. It dispatches `land.yml` on that ref with `id`, `base` (the main commit it composed on) and
   `head` (the composed commit).
3. The run is named `land <id>` and uploads the artifact `land-verdict` holding `land-verdict.json`:
   `{id, base, head, verdict, blocked_by, failing, flaky, inherited, legs, run_url, secs}`.
   `flaky` (failed, then passed on rerun) and `inherited` (also fails on `base`) are lists of
   `{leg, test}` and never block.
4. `verdict` is `land_pass`, `land_fail` or `land_unmeasured` (no answer, never a pass; submit again).
   A run that ends with no artifact is `land_unmeasured` too.
5. On `land_pass` the caller pushes to main. If main moved, it composes again.
6. The caller deletes the ref after it reads the verdict.

To check a commit already on main, use the last good main commit as `base` and that commit as
`head`. `base` equal to `head` is refused, since there is no change to pick tests from.

Files: `.github/workflows/land.yml`, `scripts/land-runner/` (`provision.py` makes the machine,
`setup.sh` sets it up, `job-started.sh` is the refusal, `run.py` the driver), `scripts/test-land-runner.sh`.

## On GKE (owner, 2026-12-24, MSG-165468)

The owner moved the pool off Hetzner onto Mixpeek's GKE runners: "do that instead of hetzner so if
we improve cicd then both mixpeek and amux dev improves". `amux-cicd` builds it; `mixpeek-cicd` owns
the cluster's runners and agreed on 12-24 with five conditions, kept below.

| piece | where |
|---|---|
| Runner group | org group `amux-land` (id 9), visible to `mixpeek/amux` alone, public repositories allowed. It sits beside Mixpeek's `mixpeek-ci` group (id 8, `mixpeek/mixpeek` alone), so neither repository's jobs reach the other's runners. GitHub does not take a wildcard branch in a group's workflow pin, and checks run on `land-ci/<id>` branches, so the pin stays off and `job-started.sh` is the refusal, as on the box. |
| Image | `ghcr.io/mixpeek/amux-land-runner`, from `scripts/land-runner/Dockerfile` by `land-runner-image.yml` on GitHub's hosted runners: setup.sh's tools, the pinned Rust 1.97.1 and nextest, `job-started.sh` as `ACTIONS_RUNNER_HOOK_JOB_STARTED`. |
| Scale set | `amux-land` in namespace `ci-runners` (the ARC controller watches that namespace alone), label `amux-land`, so `land.yml` is unchanged. Rendered by Mixpeek's `ci/runner/gke/render.py`. |
| Warm state | its own ReadWriteOnce volume at `/home/runner/land-state`, in us-east1-b: c3d spot was stocked out in c for most of 12-24. |
| Node | the `ci-eph-spot` pool (c3d-standard-16 spot, about 0.17 USD an hour, only while a check runs), its maximum raised 1 to 2 so an amux check never takes Mixpeek's node. |

mixpeek-cicd's conditions: no PVC in us-east1-c; none of Mixpeek's cache labels on amux pods
(`mixpeek.com/ci-cache`, `app.kubernetes.io/part-of=ci-runner`), or their runners follow ours to a
node without their volume; the raise also moves a customer's plane, so it lands outside 06:00-16:00Z
with an estate line naming MSG-165468 and a word to that customer's lane; pods sized to fit beside the
cold cargo pod (6 CPU, 40Gi) on a node that allocates about 15.8 CPU and 57Gi; tell mixpeek-cicd when
it lands, so ci-gke-cargo can go to two runners on the second node.

## Hetzner retired (owner, 2026-12-25, MSG-166663)

"If we no longer use hetzner for cicd make sure we remove it and ensure we're using cicd (with
mixpeek) optimized." Until then the box ran 37 of the last 38 checks and the GKE set one, because a
round never had two checks out: the GKE check took 1569 s against the box's 1650 s p50, so the box
bought no speed. The pool's search now sends two checks at once (fc0ab82d8), so the pool is two GKE
runners:

- Two scale sets, `amux-land` and `amux-land-2`, each one runner on its own warm volume
  (`amux-land-state`, `amux-land-state-2`), both labelled `amux-land`, so `land.yml` is unchanged and
  GitHub hands a check to whichever set is free (Mixpeek 59e181bdd1a, `render.py` AMUX_LAND_SETS).
- Each pod requests 8 CPU, so the two never share a c3d node, and the cold cargo pod fits beside
  either: `ci-eph-spot` stays at a maximum of 2. A second runner costs about 0.17 USD an hour of
  spot, only while it runs a check; the box cost 138 USD a month whether it ran or not.
- The box was drained (deregistered once its last check ended, so none was cut off) and deleted
  with `provision.py down --approved MSG-166663`; `land-gate.log` has the
  `hetzner_runner_deregistered` and `hetzner_land_machine_deleted` lines.
- `amux-land-state-2` starts empty, so the first check on `amux-land-2` builds cold.

## Light lands on hosted machines (2026-12-26, MSG-166772)

A light gate (`land_gate_weight.py`: no Rust test selected, no server to build) ran on the owner's Mac in
one slot. Its tests now go to `land-light.yml`: two jobs on GitHub's standard `ubuntu-24.04` machines,
which are free for a public repository. `AMUX_LAND_GATE_LIGHT_HOSTED=0` turns that off. The first live
land took 143 s for its tests, both jobs started within 3 s (run 51941038502).

- **The same selection.** `scripts/land-runner/light.py` imports `land_gate.py` from the base commit and
  calls its own legs. It only divides them: job a runs the checks, the harness guard and a share of the
  script tests; job b runs the browser specs, the SPA suites and the rest of the script tests.
- **What did not run is not a pass.** Each part reports what the gate selected and what it ran. The job
  that ends last adds the reports up; a part that is missing, short, unmeasured or for another commit
  makes the verdict `land_unmeasured`, and a lost job leaves no verdict at all.
- **No answer means the old route.** The gate tests on the Mac as before, and logs
  `verdict=land_light_check result=<why>`, when a job has not started 45 s after the dispatch
  (`AMUX_LAND_GATE_LIGHT_START_S`), when nothing has come back in 900 s, or when the answer is not a
  pass or a red. The run is cancelled.
- **The browser tests' server** is one `rust.yml` built on main: from its cache (`server-bin-<key>`), else
  from the artifact a run keeps for a day (`main-server-<key>`), once GitHub's record says that run was a push
  or schedule of `rust.yml` on main. One built from exactly these Rust files comes first, then the newest by
  commit time when its commit is at most 3 hours behind the land's base. The verdict names the commit and how
  far behind it is. With one that is not exact a pass stands and a red is no answer, so an old server never blocks a good change. The gate asks
  before it dispatches, and tests on the Mac when there is none (`verdict=land_light_server source=none`). It
  reads the answer from one file for the whole Mac, `~/.amux/land-ci/main-server.json`, which a light gate
  refreshes in the background when it starts and the file is over 4 minutes old. It waits 10 s for that at most.
  The hosted job chooses the server itself, so a stale file costs a fallback at most. It serves the change's dashboard through
  `AMUX_DASHBOARD_DIR`. Each run proves that first: it adds a style rule of a random name to a copy of `app.css`, starts
  the server on it and asks for the file.
- **Trust.** The job's token reads the repository and its Actions runs, and writes neither. It runs on the land's own branch, and
  GitHub keeps a branch's caches from main and from every other branch, so a land cannot leave anything
  that a later run uses. A change to `land-light.yml` itself is tested on the Mac.

Measured on 2026-12-26, tests only (the review runs beside them on the Mac in either route):

| land | on the Mac | hosted, dispatch to verdict | what set the pace |
|---|---|---|---|
| 9ff99ae59, deploy scripts: 3 checks, 12 script tests, 5 specs | cut at 1,800 s, no answer | 143 s, 3 s of it queueing (run 51931969184) | test-land-gate-slots.sh, 97 s by itself |
| 63297ee45, a chaos test: 5 specs | 165 s | 85 s, 5 s of it queueing (run 51930441172, all parts in one job) | the fetch and setup, 50 s |
| dfa862912, one dashboard unit test: 300 of them, 5 specs | 96 s with its review, on a quiet Mac | job b 101 s, plus 166 s of queueing (run 51931202140) | the queue |

The queue is the limit: the organisation runs 20 hosted jobs at once.

## Rust lands on hosted machines (2026-12-26, MSG-166772)

A land that waits for a pool runner may also ask for GitHub's machines when
`AMUX_LAND_GATE_HOSTED_RUST=1`. Off by default, and it needs the repository variable `LAND_WARM` at 1.

- **A land runs once.** One loop holds both requests. A pool runner that comes free cancels the hosted run
  while that still waits for a machine. When every hosted job has started, the land leaves the pool's line,
  before a test begins. A hosted run that gives no answer puts the land back at the place it had, and it
  does not try again. A request that has not started in 45 s is withdrawn and made again after 300 s.
  At most two lands use hosted machines at once (`AMUX_LAND_GATE_HOSTED_MAX`).
- **Three arm64 jobs** (`land-hosted.yml`), about 30% faster at compiling than x64 and free as well. One links
  the change's server, hands it to the others and runs the integration tests; one compiles and runs the
  unit tests and nothing else; one runs the checks and push hooks. The first and the last share the browser
  tests. The tests are the ones `land_gate.py` of the base commit selects.
- **It starts from main's build.** `land-warm.yml` builds main after each push that changes Rust and keeps the
  dependencies and the incremental data, 1.7 GB for each half, as artifacts. A land compiles what differs.
- **Which build it trusts.** The gate names a run. Before a byte is fetched the land's job asks GitHub for that
  run's record and refuses it unless the workflow is `land-warm.yml`, the event a push, the branch main and
  the result success, in this repository. GitHub writes those fields. A land's own run is a
  `workflow_dispatch` on `land-ci/<id>` whose token can only read, so it cannot add to a run of main.
- **Memory.** The unit tests' one compile needs more than the machine's 16 GB: 4.2 GB of swap were in use in a
  warm compile, of 20 GB added. If the kernel kills anything during a part, a failure in it is unmeasured and
  the pool decides. That compile has a machine to itself because a browser beside it slowed it from about
  240 to 632 s and made a browser test fail that passes elsewhere (run 51945684904).
- **A browser failure is judged on main's own server**, which `land-warm.yml` keeps too, when it was built from
  the same Rust files. Otherwise the failure is unmeasured.

- **A red is the land's answer**, with the failing names. A change that does not compile says so with the
  compiler's words.

Measured on 2026-12-26, two jobs at a time. Seconds of each job; the verdict and the number of Rust tests were
the pool's every time:

| land | runs | result | unit | link, integration, browser | checks, browser |
|---|---|---|---|---|---|
| session_verbs.rs, 800 tests, 12 specs | 3 | pass | 334 to 568 | 438 to 695 | 300 to 319 |
| small Rust change, 232 tests | 4 | pass | 203 to 316 | 296 to 313 | 54 to 69 |
| dashboard only, 786 tests | 3 | pass | 171 to 205 | 276 to 296 | 226 to 263 |
| planted test failures | 1 | fail, both named | 615 | 621 | 64 |
| does not compile | 1 | fail, the error named | 713 | 571 | 45 |
| planted browser failure | 1 | fail, named | 294 | 299 | 90 |
| a build main did not make | 1 | unmeasured | 37 | 42 | 40 |
| memory taken away until the kernel killed the build | 1 | unmeasured | 234 | 632 | 164 |

The machines vary: one server build took 136 s in one run and 255 s in the next. A replay of 23 hours of lands with
two hosted at once took the wait and check of a Rust land from 1,492 to about 860 s at the median and from
12,292 to about 4,100 s at p90, with main's own runs unchanged (an estimate).

Log: `land_hosted_check result=`, `land_hosted_no_start how= why=`, and `via=hosted` on `land_pool_one`.
