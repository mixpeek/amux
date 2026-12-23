# A runner pool for land checks

Owner, 2026-12-23 (MSG-164549): set up a dedicated CI runner pool so `amux land` stops running
its tests on the Mac. Status: designed. **The machine is not provisioned; it waits for the owner's
yes on the monthly cost below.** `amux-cloud` owns the pool and its workflow. `amux-frustrations`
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

- `land.yml` is triggered by `workflow_dispatch` alone. `scripts/ci-self-hosted-guard.py` already
  fails CI if a pull request can reach a self-hosted job.
- The machine gets its own network and no Google service account, so code under test cannot reach
  Mixpeek's cluster or data.
- The test job has a read-only token. A separate job on a GitHub-hosted runner holds the write
  token and pushes; it runs no code from the change.
- Runners register once with a one-hour registration token. The amux GitHub App cannot manage
  runners today (403), and giving it repository administration would give that to every worker.

## What runs where

| check | where |
|---|---|
| Rust, e2e, script checks, push hooks | the pool, by `land_gate.py --no-review` on the composed tree |
| Review | stays with the caller on the Mac: model calls, light on CPU, and it needs a Claude login that must not sit on a runner |
| Recorder and other Mac app tests | a GitHub-hosted Mac runner |
| Changes to `[owner]` paths | not accepted by the pool; the approval check needs the owner's server |

## The hand-off

1. The caller composes the change on `origin/main` and pushes it to `refs/heads/land-ci/<id>`.
2. It dispatches `land.yml` on that ref with `id`, `base` (the main commit it composed on), `head`
   (the composed commit) and `push` (`true` to land on green, `false` for a bisect probe).
3. The run is named `land <id>`, so the caller finds it without listing every run.
4. The run uploads `land-verdict.json`:
   `{id, base, head, verdict, blocked_by, failing, flaky, landed_sha, run_url, secs}`.
   `verdict` is `land_pass`, `land_fail`, `land_stale` (main moved and the push was refused) or
   `land_unmeasured` (no answer, never a pass).
5. With `push: true` the caller sends its review verdict before dispatch, so nothing lands
   unreviewed.
6. The caller deletes the ref after it reads the verdict.

Batching, bisecting, reverts and wakes use only this contract.

## Order

1. Owner approves the cost.
2. Machine, runners labelled `amux-land`, warm target directory and Playwright browsers.
3. `land.yml`, proved by one good change that lands and one broken change that is refused.
4. `amux land` switches over behind a setting, with the Mac gate as the fallback.
