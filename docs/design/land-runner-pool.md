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
