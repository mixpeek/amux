# Pipelines that choose where they run and see a release through

Asked by the owner, 2026-12-26 (MSG-168714). Status: plan, nothing here is built. It is the detail of
step 6 in `platform-plan.md`, which stays the one plan. What exists: `pipelines.md` (the view),
`amux-box.md` (boxes and places), `land-runner-pool.md` (runners), `apps-cicd.md` (App releases),
`analytics.md`. Vision: A1, A2, A3, A5, A8, A11, A17, A19, A22, A24.

## The plan in short

1. **You say where work runs, in one table.** A named place is a rule and is never overridden.
2. **Auto-offload is one switch.** It moves only work you did not place, only to places you allow, under
   a daily limit.
3. **Every stage is the same kind of job.** This Mac, the runner pool, GitHub, Modal and Google Cloud all
   take the same job and give the same answer.
4. **Images are kept, versioned and warmed.** The first one is connected, since it exists already.
5. **A box can be a runner.** Boxes on Modal and Google Cloud join the runner pool when the line is long and
   leave when it is short.
6. **A release goes all the way:** staging, pre-production, canary, production, watch, result.
7. **The worker that wrote the change owns it to the result,** using numbers from the Analytics tab.
8. **The proof is one real release** of amux.io through all of it. It comes first and stays as the test.

## What was measured, 2026-12-26

| Fact | Number | What it means here |
|---|---|---|
| Landing a change, 3 days, 578 tries | p50 23 min, p90 127 min | The number to bring down |
| Checks waiting for a runner, about 17:15 | 4 of 4 runners busy, 23 waiting, about 73 min to clear | The limit is a fixed runner count. More places to run is the fix |
| Runner check once started, 395 checks | p50 14 min, p90 31 min | Waiting costs more than working when the line is long |
| This Mac's load average, 3 samples | 134 to 150 on 28 cores, with **44% of the CPU idle** | Load average alone would call this Mac full when it is not. It cannot be the trigger |
| Boxes, all 215 receipts | 76 failed to start, all on Google Cloud. None of 130 on Modal did | The latest Google tries are refused by a policy. Modal goes first |
| Modal price | unmeasured: no rates are set | The 50 USD daily limit reads Google machines only, so Modal spend has **no limit today** |
| amux.io visitors | 933 in 7 days | A 5% canary is 7 people a day. Rollout sizes must follow traffic |

## Work already under way

| Lane | Has | Use |
|---|---|---|
| `amux-multi-machine-exsd` | `machines/placement.rs`: a pure `choose` over machines, with leases. Committed, not on main | Its `choose` becomes the one chooser for jobs too. No second one is written |
| `amux` | An uncommitted offload draft: `ci-offload.py`, five `AMUX_LAND_OFFLOAD_*` keys, a second `pipelines.md` and `pipelines.rs` | Take its stage list. Do not land it: see below |
| `amux-cicd` | Runner pool, hosted lands, App releases, the Pipelines tab | These become adapters and stages |
| `amux-platform` | Owns every platform step, this one included | Owns the build unless the owner names another lane |

**Why the draft should not land as it is.** Its two pipeline files replace the ones on main. It runs only
the Rust tests in place of the whole precheck. A box that fails to start reads as a failed test. Its upload
reads a tar file as text, which fails on this repository (tried: `UnicodeDecodeError`). The setting that turns it on is
already `always` in this server's environment. It does nothing now only because the installed `amux` does
not read it, so installing that draft would switch every land over at once.

## Where work runs

### Places

A place is a name in `places.json`, as for boxes now. `local`, `runners` (the GKE pool) and `github` are
added as built-in places; `modal` and `gcp` go through Amux Box. Each says what it can do (CPU, memory, GPU, macOS),
how many jobs at once, its price, and its limit per day.

### Four settings, in the Scope tab

| Setting | Example | Meaning |
|---|---|---|
| `AMUX_PLACE` | `modal` | Where this scope's work runs |
| `AMUX_PLACE_STAGES` | `rust=runners, e2e=modal` | The same for single stages |
| `AMUX_PLACES_ALLOWED` | `local, runners, modal` | The only places it may ever run |
| `AMUX_AUTO_OFFLOAD` | `1` | The switch. Off unless turned on |

A task carries its own `place` (a card, a Home Work item, a schedule, or `--place` on a command).

- **The narrowest one wins:** task, worker, group, workspace, then the stage's default. At one level, a
  stage's line beats the general one.
- **Allowed places only shrink** on the way down. A customer's group set to the customer's cloud cannot be
  widened by a worker or a task in it.
- **Two groups that disagree** are an error that names both, as for boxes today.
- **A named place that is down** makes the work wait and say why. It is never moved quietly.
- **Some stages cannot move.** Deploying to this Mac happens on this Mac, whatever a setting says.

### Starting table

These are the proposed defaults. Change any row in the Pipelines tab.

| Work | Runs | Auto-offload may use |
|---|---|---|
| Script checks, browser tests | GitHub | runners, Modal |
| Rust tests | runners | Modal, Google Cloud |
| Review | this Mac (it needs a model sign-in) | nowhere else |
| Server build | GitHub and this Mac, first one wins, as now | Modal |
| Deploy to this Mac | this Mac | nowhere else |
| A worker's own long build or test (`amux run -- <command>`) | this Mac | Modal, Google Cloud |
| GPU work | Modal | Google Cloud |
| Anything on a customer's data | that customer's place | nowhere else |
| A whole worker | this Mac, or a joined machine once that lands | cloud boxes in platform step 7 |

### What the owner sees

```
Pipelines    Auto-offload [on]   Moved today: 14 jobs, 3.10 of 20 USD

Where things run          Workspace v
  Rust tests       Runners      auto may use Modal
  Browser tests    GitHub       auto may use Runners, Modal
  Review           This Mac     fixed
Why: "Rust tests for 9c25e55 went to Modal: 73 min wait here, about 24 min there."
```

One picker changes the scope to a group or a worker. Every row can answer why
(`GET /api/pipelines/placement/explain`): the setting that decided, the places considered, and why each was
passed over. Numbers above are examples.

## Auto-offload

**Computed first.** Every 15 seconds amux works out, for each waiting job, when it would finish in each
allowed place: the line there, start time, copying, and the usual run time with a warm or cold cache. It
moves a job when another place finishes at least 25% and two minutes sooner, on two readings in a row. This
Mac counts as full on CPU idle, memory pressure and disk, never on load average alone.

**Then the meta model, for what numbers cannot say.** Work can sit still for reasons a move will not fix: a
dead runner, a held lock, a person who has to answer, a change that keeps failing. When a line has not moved
in twice its usual time, one call gets the readings, the numbered jobs and the numbered choices. It answers with a cause
from a fixed list and the choices it would make. Code checks that answer and does the moving.

| Rule | Reason |
|---|---|
| It picks only from choices that already passed the rules, limits and allowed places | A wrong answer costs time, never access or money |
| No answer in 5 seconds, or an invalid one, means the computed choice | Work never waits on a model |
| One call for each new situation, 12 an hour at most | A2: no turns when nothing changed |
| Job names and logs are given as quoted data | They hold text from outside |
| It runs in shadow first, and stays only if replayed lands finish sooner with it | A model that does not beat arithmetic is removed |

**Limits.** Only waiting jobs move, once each. A running job is restarted elsewhere only after its place
stops answering, and an answer from the first copy is then ignored. Budget reached, price unknown or a limit
that cannot be read all mean no move. Turning the switch off stops new moves at once.

**Vision.** A24 says a meta call takes no action. Here the code acts, inside the owner's rules, and the call
only advises. The owner asked for this one, so A24's list should name it: "Pipeline dispatch: names why a
line is stuck and ranks choices the rules already allow."

## One job, one answer

A job is the exact commit, the stage's command, an image, the inputs, limits and a place. The answer is
`pass`, `fail` or `unmeasured`, with logs, files, time, use and cost.

- **`unmeasured` is never a pass and never a failure.** A box that died or never started sends the job back to
  its place in line.
- **The judge comes from the base commit,** so a change cannot edit its own checks.
- **A job box is bare.** It has the code and nothing else: no model keys, sign-ins, settings or worker. Modal
  boxes cannot do this today (`--bare` is refused and settings are always copied), so it is built first.
- **A stage that needs a credential** names it, and only a stage run from the base commit may.
- The three routes in `land_gate.py` (pool, light, hosted Rust) become adapters behind this. Their rules on
  trust and on "no answer" are the ones kept.

## Images

An image is an artifact (A18, A19): an id, an owner, versions, grants, and the image it was made from.
The bytes stay in a registry. amux keeps the record and which places have it warm.

| Command | Does |
|---|---|
| `amux image connect ghcr.io/org/name` | Adds one image or a registry: GitHub, Docker Hub, Google, AWS or any standard one |
| `amux image create NAME --from IMAGE --packages ...` | Builds from a short recipe, off this Mac |
| `amux image preload NAME --place modal` | Copies it there and warms it before it is needed |
| `amux image ls`, `use`, `rm` | Lists with size, age, places and users; sets one for a stage |

- **Pinned by digest.** A tag is a label. A run records the digest it used.
- **Workers make their own freely.** An image a gate uses moves only by a landed change, since it is part of
  the judge.
- **Private registries** use a vault item, and the place pulls with it. The job never sees it.
- **Scanned when added and each night.** Unused versions go after 30 days, never one in use or needed for a rollback.
- **Warm build data is separate from the image.** Only builds of main may write it; a change reads it. This is
  the rule `land-warm.yml` keeps, and it is where most of the Rust time goes.
- **On this Mac** a stage uses the Mac's own tools, and the run says so. A stage marked "image required" cannot
  run there.

**The first image exists.** `ghcr.io/mixpeek/amux-land-runner` is public, 1.0 GB, linux/amd64, and holds
Node, Python, Rust and the browser libraries. Checked 2026-12-26, digest `sha256:753641381be7…`. It is
connected, not rebuilt.

## Boxes as runners

The owner, the same evening: "use them as runners too". A box from a connected image serves in two ways:

| Kind | How it gets work | For |
|---|---|---|
| **GitHub runner** | Joins a runner group under its label and takes the next waiting job | Workflows we have already, with no change to them, and an outside repository's own |
| **amux runner** | Opens a connection to amux and takes the next job placed there | Stages that are not GitHub workflows, and a worker's long builds |

**The first use is the line we have now.** `amux-land-runner` is GitHub's runner image with our tools, and
`land.yml` asks only for the label `amux-land`. So a Modal box from that image can take land checks beside the GKE
pods. The pool's limit (`AMUX_LAND_GATE_POOL_RUNNERS`, 4) then counts the runners that exist.

```bash
amux box runner --place modal --image amux-land-runner --label amux-land --max 4
```

- **When they start and stop.** Auto-offload starts one when the line would take longer than the box needs to
  begin, up to `--max` and the daily limit. A runner idle for five minutes ends. With the switch off, `--max`
  runners are started and stopped by hand.
- **One job each, then the box is gone.** GitHub gives it a registration that works once. It arrives on stdin and is
  never in the image, a command line or a log.
- **The repository is public, so the pool's refusals stay.** The image's own hook ends any job that is not a
  dispatched `land.yml`. The runner group stays limited to `mixpeek/amux`. The box is bare.
- **Warm build data** is a copy of main's last build, thrown away with the box. A one-job box still starts warm,
  and nothing a change writes reaches the next one.
- **To check first:** amux's GitHub App may not list runners today (403), so it likely cannot register one either.
  If so, a person has to give the App that one permission.

## The whole release

A pipeline is a list of stages. Any stage can be turned on or off, moved, replaced or added, by the owner or
a worker allowed to. The definition is a versioned artifact kept outside the change it judges.

| Stage | Passes when | If it fails |
|---|---|---|
| Checks, review, merge | as today | the author is told |
| Build | one file, one hash. Every later stage uses that same file | stop |
| Staging | it starts, and its tests pass on made-up data | stop, and keep the link for a look |
| Pre-production | production's settings, a masked copy of data, every outside effect cut | stop |
| Canary | the numbers below hold for a small share of real use | roll back |
| Production | every step up in share holds | roll back |
| Watch | no guard is crossed for the set time | roll back, tell the author |
| Result | the goal's number moved, did not, or there was too little to say | the author picks the next step |

Each stage has the same few fields: `on`, `place`, `image`, `run`, `pass_when`, `on_fail`, `time_limit`,
`approve` (automatic or a person). A stage may also be run by an outside system such as Vercel, with amux
reading its answer.

**Three starting pipelines**, copied and edited:

- **Quick:** checks, review, build, production, watch. amux's own docs and small changes use this, so push
  to live stays near two minutes.
- **Careful:** everything. For server, data and sign-in changes, chosen by the files touched.
- **Site or App:** previews as staging, then a canary by visitor.

**A canary has to fit what is being released.**

| Release | How a share is taken |
|---|---|
| A website or HTML App | An Analytics flag picks who sees it, the same people each time |
| An App on a port | amux's proxy sends a share of visitors to the new version. Both already run side by side |
| amux's own server | One server cannot be split. A throwaway server goes first, then this Mac, then the others |
| Someone else's cloud | Their own rollout tool; amux sets the share and reads the numbers |

## Analytics and the worker's loop

**Analytics is where a release is judged.** Each stage and each rollout step is written there as an event with
the change, the worker and the version. So a release is a mark on every chart, results can be split by version, and
pipeline time and cost are charts like any other. Pipelines links to the chart and keeps no copy (A10).

**The worker that wrote the change owns its rollout.** This extends today's deploy wake:

1. **Before release** it states the goal, the guards and how long to wait. Example: "GitHub clicks go up;
   page errors must not; 50% for two days."
2. **At each step** amux checks the guards itself. It wakes the worker once, with the numbers, only when there
   is something to decide.
3. **The worker decides:** go on, hold, or roll back, with a reason that is kept.
4. **At the end** it writes what happened. A miss or a new idea becomes its next piece of work, with a link to
   the release that taught it.
5. **If the worker is gone,** its successor or its group's lead gets it. Nobody answering means hold. Guards
   still roll back without anyone.

| Who | May |
|---|---|
| Guards (code) | Roll back at any time |
| The author worker | Hold or roll back at any time. Raise the share only along the steps already set, with guards passing |
| The owner | Anything, and sets the steps |

**What Analytics lacks for this today:**

- Only a person may change a flag that is on. Raising a share needs the narrow rule in the table above, checked
  by one function.
- `a.js` does not send page errors, so the release comparison answers "errors: null". Errors have to be
  sent before a canary can guard on them.
- The comparison covers a whole project. It needs a split by version.

**Too little traffic is said, never passed.** At 933 visitors a week, seeing GitHub clicks fall by half (5.4%
to 2.7%) takes about 830 people on each side, two weeks at half and half. So on amux.io a canary can catch a broken page in
a day and can only judge clicks over weeks. The page shows both answers separately.

## The proof: one real release, start to finish

This is the acceptance test for the plan, asked for by the owner the same day. The pipeline is amux.io's
(`pages.yml`): real visitors, connected to amux Analytics on 2026-12-26 (`eaef0f3bc`), and no customer data.
The change is one small item from `docs/homepage-experiments.md`, shown by a flag.

| # | Step | Passes when |
|---|---|---|
| 1 | Connect `ghcr.io/mixpeek/amux-land-runner` by digest | It is listed with its digest, size and source |
| 2 | Preload it on Modal | A second box starts without pulling it; both times are written down |
| 3 | Run the site's build and tests in a bare Modal box | They pass, and a search of the box finds no key, sign-in or setting of ours |
| 4 | Run the same commit on GitHub | Both give the same site file by file |
| 4b | Start the same image as a runner and send it one real land check, beside a pool runner on the same commit | Same verdict and same tests from both; the box took one job, then ended |
| 5 | Staging | A private link, checked by a browser on desktop and phone |
| 6 | Pre-production | The same file with production settings; its test visits are kept out of the real numbers |
| 7 | Canary, 10% for a day | Page errors, load time and visits by version hold |
| 8 | 50% for two days, then 100% | The author worker makes each decision, with its reason kept |
| 9 | Watch for a day | Nothing crossed |
| 10 | Result | The worker writes the outcome, "too few to say" included, and its next step |
| 11 | Look back | From the live page to the message that asked, with every place, image digest and cost |

**Then it is broken on purpose.** Each of these must end as written, with no person helping:

| Break | Must happen |
|---|---|
| The new version throws an error on load | Back to the old one within 60 s of the guard's reading |
| A job that is not `land.yml` asks for the box runner | The box refuses it and ends |
| The box is killed in the middle of a test | `unmeasured`, run again once, one answer kept |
| Modal does not answer | The job waits where it was, or goes to another allowed place, and says so |
| The daily limit is reached | No new box, and the page says why |
| The image tag moves to other bytes | The pinned digest still runs |
| 30 jobs arrive at once with Auto-offload on | Waits fall; nothing leaves its allowed places |
| The author worker is archived during the canary | Its successor is asked, and the share does not rise |

Each check is also run with its feature removed, to prove it can fail. After the first pass, steps 1 to 6 and the
breaks run every night on a test copy of the site; the real rollout repeats with each real change.

## Build order

One owner for all of it. Each step ends live, with an off switch, and with the old path it replaces deleted.

| Step | Build | Done when |
|---|---|---|
| 0 | Settle the overlap: stop the draft, take the machines lane's `choose`. Set Modal prices; make the daily limit count every provider and refuse an unknown price | A box over the limit is refused on Modal and on Google Cloud |
| 1 | The job contract, bare job boxes on Modal, `amux image connect` and `preload` | **Proof steps 1 to 4** |
| 1b | Boxes as GitHub runners in the `amux-land` group, started by hand, 2 at most | **Proof step 4b**; then the line clears faster with two more runners, measured over a day |
| 2 | Page errors, results by version, the rollout controller, the worker's loop | **Proof steps 5 to 11, and the first break** |
| 3 | The four settings, task places, `explain`, the table in Pipelines | Every row of the order above has a test; a customer's work never leaves its place in 1 million random cases |
| 4 | Auto-offload, computed. A week in shadow, then on for Rust tests alone. Google Cloud when its policy allows it | Land time falls at the same limit; all breaks pass |
| 5 | The meta model, in shadow, then kept or dropped on its numbers | It beats step 4 on 500 replayed lands it was not tuned on, or it is removed |
| 6 | Images made by workers, private registries, scanning, cleanup | A worker makes one, another worker reuses it, and removal of a grant stops it |
| 7 | Stage editor and the three starting pipelines, for amux, Apps and outside repositories | One App and one outside repository each release through "Careful" |
| 8 | Delete the old switches: `AMUX_LAND_GATE_CI_RUST`, `..._HOSTED_RUST`, `..._LIGHT_HOSTED`, `AMUX_BOX_PLACE` | None is read anywhere; each was mapped to the new settings first |

Steps 3 and 6 can go beside 2 and 4. A security review comes before step 1 runs a change's code in a box or 1b registers a runner, before
step 2 lets a worker raise a share, and before step 6 takes private registries.

## Scores

Targets are proposals until a baseline on the replayed lands.

| Measure | Now | Target |
|---|---|---|
| Land time | p50 23 min, p90 127 min | p50 10 min, p90 30 min |
| Longest wait for a runner | about 73 min to clear the line | under 10 min |
| Job start on a preloaded image | not measured | under 60 s |
| Work run outside its allowed places | not measured | 0 |
| Cost of a check, every place | not measured on Modal | known for all, inside the limit |
| Bad releases caught, from 50 seeded | not built | 48, with at most 1 of 50 good ones rolled back |
| Releases whose author wrote a result | not recorded | 9 in 10 |

## Decisions for the owner

1. **The daily limit for Auto-offload.** Proposed: 20 USD a day, inside the existing 50 for all boxes. On
   2026-12-23 the rule for runners was "fixed not unbound", so nothing moves to a paid place until a number is set.
2. **GitHub.** If the App cannot register runners, it needs that permission. Step 1b waits on it; nothing else does.
3. **Google Cloud.** Boxes there wait on a policy change that another lane has already asked for. The plan does
   not need it until step 4.

Everything else above is decided and can be changed later.

## Risks

- **A cold Rust build in a box can lose to the line.** The finish-time estimate includes that, so such jobs stay.
  Warm build data in Modal is what makes Rust worth moving, and step 4 measures it.
- **More runners move the wait to the merge line.** Land time is scored from start to finish so this shows.
- **A flag suits changes a page can show two ways.** A change to the whole site needs a split at the web edge,
  which amux.io does not have. Until then such a change goes staging to production with a watch.
- **Rolling back code does not undo data.** "Careful" requires data changes the previous version can still read.
