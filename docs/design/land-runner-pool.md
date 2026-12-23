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

Google Cloud list prices for us-east1, read from the billing catalog on 2026-12-23, at 730 hours.

| option | machine | per month |
|---|---|---|
| **Recommended** | one `c3d-standard-30` spot (30 vCPU, 120 GB) + 300 GB disk | about $270 |
| No interruptions | the same machine, on demand | about $1,025 |
| Cap | two spot machines | about $540 |

- Start with one machine and four land slots. The second is added only if lands queue, and the
  pool never grows past two without a new yes from the owner.
- Memory sets the slot count: one `rustc` on `amux-server` peaks at 6.8 GB, a job can run two.
- Google can take a spot machine back at any time. The run then ends with no verdict, which is
  never a pass, and the caller submits it again.
- Prices exclude tax and network egress.

## Security: the repository is public

- `land.yml` is triggered by `workflow_dispatch` alone, which takes write access to the repository.
  `scripts/ci-self-hosted-guard.py` fails CI if a pull request can reach a self-hosted job.
- That guard reads the workflows on main. A fork's pull request runs the fork's own workflow files,
  and one of those could name our label, so the runner refuses for itself: `job-started.sh` runs
  before every job and ends any that is not a dispatched `land.yml`.
- The machine accepts no inbound connection, has no route to Mixpeek's network, and holds no cloud
  service account.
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
   `{id, base, head, verdict, blocked_by, failing, flaky, legs, run_url, secs}`.
4. `verdict` is `land_pass`, `land_fail` or `land_unmeasured` (no answer, never a pass; submit again).
   A run that ends with no artifact is `land_unmeasured` too.
5. On `land_pass` the caller pushes to main. If main moved, it composes again.
6. The caller deletes the ref after it reads the verdict.

To check a commit already on main, use the last good main commit as `base` and that commit as
`head`. `base` equal to `head` is refused, since there is no change to pick tests from.

Files: `.github/workflows/land.yml`, `scripts/land-runner/` (`setup.sh` is the machine's startup
script, `job-started.sh` the refusal, `run.py` the driver), `scripts/test-land-runner.sh`.
