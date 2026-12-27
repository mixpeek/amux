# Pipelines for any work, seen through to the result

Asked by the owner, 2026-12-26 (MSG-168714, and four follow-ups the same evening). Status: being built since 2026-12-26 (MSG-168876); "Build order" says what exists. It is the detail of
step 6 in `platform-plan.md`, which stays the one plan. What exists: `pipelines.md` (the view),
`amux-box.md` (boxes and places), `land-runner-pool.md` (runners), `apps-cicd.md` (App releases),
`analytics.md`. Vision: A1, A2, A3, A5, A8, A11, A17, A19, A22, A24, A25.

## Any work is a pipeline

The owner, 2026-12-26: "anything can be part of a pipeline ... each of these are verifiable steps no different than code and the
worker has hooks to receive each one as they happen so it can drive to completion."

A pipeline is the steps a piece of work takes, each with a way to tell that it is done. The worker sets them out first, then is told
as each one happens. Code is one template. An accountant's month-end is another:

| Step | Done when | How amux hears | If it does not happen |
|---|---|---|---|
| Make the workbook | It opens, and has the sheets the template names | The file is saved (*to add*) | The worker goes on |
| Enter the month | Totals match the bank's export to the cent. Code checks it | The sheet changes (*to add*) | It names the rows that differ |
| Email the boss | The message left, with that version attached | The send is approved and sent (*to add*) | Held for the owner, as every outside email is |
| Boss approves | A reply from the boss's address that approves **that version** | `email.received`, live today | A reminder after two days, drafted for the owner's yes |
| Post it | The books show the entry | The connector's answer | Stops and says what was refused |
| Result | The month is closed, and how long it took | The last step | |

Nothing here is special to accounting, and nothing in amux knows what a month-end is. The same stages, events, strip, board and stall rules serve both.

- **Ways a step can be checked:** code runs a test; a file, sheet or record holds what it should; someone outside answers; a named
  person approves; a time passes; a number in Analytics moves; or a worker judges it, which is marked as a judgment.
- **A person is proven, never assumed.** A yes needs the owner's sign-in on that request, and the record names it. A caller with no name is
  nobody, also on a server with no owner sign-in set up, where nothing can be approved.
- **A required step is never a judgment.** It closes on evidence or a person. A required rollout with too few people to say waits for a person.
- **A flag a person changes during a rollout is theirs.** That pipeline does not take it back, on this try or a later one.
- **An approval is for one version.** If the workbook changes after the boss says yes, that step opens again (A19).
- **An outside answer is a message, never a command.** A reply is matched by its sender and thread. A worker may read what it means, and
  where money or a signature follows, a person confirms it.
- **Events that exist:** email received, a CRM deal's stage, a meeting booked, a reply sorted, a call finished, a Slack or LinkedIn message, a card moved.
  **To add:** email held, approved and sent; a file, sheet or table changed; a document signed; a payment made. All come from features amux has.
- **Templates** ship for code, a website, an App, month-end, a contract, a sales deal, a hire and a research report. Each is an artifact to fork.
  A worker offers to save a pipeline as a template when it has gone well three times.

Placement, images and boxes below apply to steps that run on a machine. A step that waits for a person needs none of them.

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
8. **A pipeline has any number of stages, and each step is an event.** Worker hooks, the gate, runners and
   Analytics write them. Worker status, the board and Pipelines all read the same ones.
9. **The proof is one real release** of amux.io through all of it. It comes early and stays as the test.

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

## How accurate the page is today

Checked 2026-12-26, 17:28 to 17:40, against live processes, the land logs and GitHub's own record.

**"Stuck" means "30 minutes in one step" and nothing else** (`STUCK_S`, `pipelines.rs`). 36 of 75 changes in flight had it:

| Rows | What was really happening | Right word |
|---|---|---|
| 19 at the runners | The line was moving: 45 checks answered in 3 hours, the last within a minute | Waiting, in order |
| 9 in Mixpeek's merge line | **The real problem.** 15 waiting and 2 landed in 3 hours. amux's own line landed 18 | The line is slow |
| 6 checking on this Mac | All six processes alive, each log written to in the last 6 minutes | Running late, or its own wait |
| 2 in the light line | One slot, taken | Waiting, in order |

So the flag is on for half of everything and hides the one line that needed help. No row in the group showed a
dead process where one could be checked; the runner rows name a slot and no process, so 19 could not be.

**Times:**

| What | Found | Effect |
|---|---|---|
| Total time | On 61 of 115 live changes one stage alone is longer than the "total". When commits land together, all but one lose their time before landing | One change that waited over two hours reads 208 s |
| Stages added up | "Checks on this Mac" contains the runner check, and both are shown as steps | Parts come to 3 times the whole at the median |
| Landed | It is the time the commit was written. GitHub saw the push 179 s later at the median, 985 s at most (30 commits) | Landing looks early, and the deploy looks slow |
| Finished steps | They keep a length and no start or end | No true timeline can be drawn |
| Runner checks | Agree with GitHub within 31 to 178 s on 12 runs, the rest being hand-off | Good. Show the hand-off |
| GitHub's cancelled jobs | A job that never started still shows about 50 s of running (12 of 12 looked at) | Count a job as run only if it has a runner |
| Leftovers | A lock from November 10 is still listed | Clear by rule, with a log line |

**Hosted machines rarely answer.** Today 3 of 29 Rust requests and 10 of 36 light ones came back with a verdict;
most never started or ended with none. The runner pool answered 217 of 252. GitHub's free plan runs 20 jobs at once.
So Auto-offload must score a place by answers, never by whether it accepts work.

## Work already under way

| Lane | Has | Use |
|---|---|---|
| `amux-multi-machine-exsd` | `machines/placement.rs`: a pure `choose` over machines, with leases. Committed, not on main | Its `choose` becomes the one chooser for jobs too. No second one is written |
| `amux` | An uncommitted offload draft: `ci-offload.py`, five `AMUX_LAND_OFFLOAD_*` keys, a second `pipelines.md` and `pipelines.rs` | Take its stage list. Do not land it: see below |
| `amux-cicd` | Runner pool, hosted lands, App releases, the Pipelines tab | These become adapters and stages |
| `amux-core` | `workflow.rs` (stages) and `stall.rs` (waits and stalls), in use for the board | Extended to pipelines |
| `amux-platform` | Owns every platform step, this one included | Owns the build unless the owner names another lane |

**Why the draft should not land as it is.** Its two pipeline files replace the ones on main. It runs only
the Rust tests in place of the whole precheck. A box that fails to start reads as a failed test. Its upload
reads a tar file as text, which fails on this repository (tried: `UnicodeDecodeError`). The setting that turns it on is
already `always` in this server's environment. It does nothing now only because the installed `amux` does
not read it, so installing that draft would switch every land over at once.

## Stages and events

### Any number of stages

A pipeline is an ordered list of stages that the owner or an allowed worker names, for any kind of work. The model is on main already:
`amux-core/src/workflow.rs` gives each board column a free name, an order, a gate, a target time and a place to go
on failure. A pipeline stage is the same thing with a place, an image and a command. It is extended there; no
second model is made.

The name is free, and a fixed **role** tells amux how to treat it: `make`, `check`, `review`, `approve`, `send`,
`wait`, `build`, `land`, `deploy`, `rollout`, `watch`, `result` or `custom`. A pipeline with "Legal reads it" between staging and
canary works with no code change. Stages may run side by side, and one may need several others.

### The worker sets the stages from the task

The owner, 2026-12-26: "pipeline stages should also be assembled by the worker based on the task you give it."

1. **It reads the task and names the stages,** starting from the closest starting pipeline. A question gets one stage,
   "Answer". A site change gets the "Site or App" stages. A contract gets "Draft, Legal reads it, Signed". The person
   sees the strip with the first reply and can change it.
2. **Code checks the plan before it counts.** Stages the repository or the owner requires (checks, review, approvals) are
   added back if they are missing. A worker may add stages. It may drop only optional ones.
3. **It may change the plan as it learns,** as a new version with a reason. A stage that has passed is never removed.
4. **Each stage says how it ends:** a check that code can run where there is one, else a person or a named reviewer.

**The last stage tells a scratch worker when to go.** Today one closes after sitting idle, and only where a limit is set, so
amux guesses from silence. With stages it knows:

| The strip shows | A scratch worker |
|---|---|
| The last stage passed, nothing queued for it, no question open, no job of its own running | Closes itself, keeps its conversation, and gives back its folder and machine |
| Waiting on a machine, a line or a canary | Shuts down and costs nothing. The next event that needs a decision starts it again |
| Waiting on a person | The same, and the answer starts it again |
| A stage failed | Stays, and is told why |
| No stages were ever set | Keeps today's idle limit |

A message reopens a closed one, as now. A worker that is not scratch goes to its next task instead of closing. Unlanded
commits always keep it.

### One event for each step

The bus carries 0 events for a land, a check or a pipeline today; `deploy.wake` is the only one near it. Pipelines works
stages out from lock files and log lines, which is where the errors above come from. Each step becomes one event,
written once by whoever did it:

`pipeline.stage.waiting`, `.started`, `.progress`, `.passed`, `.failed`, `.unmeasured`, `.skipped`,
plus `pipeline.started`, `.moved` and `.finished`.

Each carries: the change, the request, the worker, the pipeline and its version, the stage and role, the try, the
place, the image, who wrote it, the time it happened, the time amux heard, and why it waits.

| Who writes it | Hook or source | Says |
|---|---|---|
| The worker's CLI | `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `SubagentStop`, `Stop`, `StopFailure` | Work started, is moving, a long command is running, handed off, finished its turn, cut off |
| Git | `post-commit`, `pre-push` | **Written** (no record of it exists today) and the true landing time |
| The gate and the lines | `land_gate.py`, the queues | Checking, place in line, verdict |
| Runners and boxes | Start, every 30 s, end | Which machine, still alive, use, answer |
| The builder | Swap and health check | Live |
| Analytics | Rollout steps and guards | Share, numbers, held or rolled back |
| Email, files, sheets, CRM, signatures, calls | The feature itself, when the thing happens | Sent, answered, changed, signed, booked |

- **The hooks are installed already** and keep their events on disk through an outage (`native-status.py`). This adds the
  change and the stage to them. No worker has to remember to report.
- **A hook says what a worker did. Only the stage's own runner says that it passed.** A worker can edit its own hook.
- **An event costs no model turn.** One wakes a worker only when it has to decide something (A2, ethos rule 9).
- **Heartbeats are kept as the latest one,** so a busy fleet does not fill the log.
- **A missing event shows as "not reported",** never as passed. A check each minute compares events with processes, git
  and GitHub, and logs every difference.
- **Isolated workers** are followed from outside: their status shows the stage, and nothing is sent to them (A9).
- **Anyone may subscribe:** `amux subscribe "my change is held at canary"` uses the engine that exists.

### What follows from an event

| Where | Shows |
|---|---|
| **Worker status** | Two things side by side: what the worker is doing, and where its work is. "Idle. Canary at 10%, 4 h left" |
| **Board** | The card carries the same stage. It moves by role: `make` is Doing, `check` and `review` are Review, landed or sent is Done, and Verified comes only after the last check on the real result passes. A stage may have its own column. The event is the evidence a gate asks for |
| **Pipelines** | The timeline, from real starts and ends |
| **Analytics** | Marks on charts, and time and cost for each stage |

A card with several changes shows the one furthest behind. A card moved by a person stays where they put it, and the
stage still shows. A worker with its board turned off has its stage in status alone.

**One component draws it everywhere.** The dot says what the worker is doing, and the strip how far its work has got, for any number
of stages. `_stageStripHtml` and `_workerJourneyHtml` in the dashboard are used on Home, the worker card and the worker's
page. They read today's three landing steps now and the events when step 1 lands. Board cards and Pipelines rows come next.

### Knowing where the work is, whatever happens

| Need | How |
|---|---|
| **The worker always knows** | At the start of a turn it gets one short line from the record: "Change 3 of 4: canary 10%, holding, next decision at 14:20". It is computed, and sent only when it changed. `amux where` prints it at any time |
| **It survives a compaction, a restart or a handover** | The record is on the server, never in the conversation. A new conversation or a successor reads the same line |
| **Nothing is lost** | Events are saved on disk before they are sent, and sent again until answered, as the status hooks do today |
| **Nothing counts twice** | Each has an id. A repeat changes nothing, and an older try cannot overwrite a newer one |
| **No stage is left without someone** | A stage always has one owner: a machine with a lease, a named person or a worker. When a lease ends, the stage goes back in line |
| **amux restarts in the middle** | It rebuilds each change from its events, then asks git, the runners and Analytics what is true now. The outside answer wins, and the difference is logged |
| **An action happens once** | Landing, deploying and raising a share carry the change's version. A second copy of the same request gets the first answer |

One writer decides stage moves on the server. Workers, hooks and runners send what they saw, and none sets the stage itself.

### What counts as stalled

`amux-core/src/stall.rs` already separates a wait that has a reason from a stall. Every waiting stage names one:

| State | Rule | What amux does |
|---|---|---|
| **In line** | Someone in front, and the line moved within twice its usual gap | Shows the place and time left. May move it if a place is sooner |
| **Slow line** | The line takes in more than it lets out for 30 minutes, or its wait passes the stage's target | Spends budget here first, if machines would help |
| **Waiting on someone** | A named person, reviewer or worker | Asks once, and never moves it |
| **Late** | Running, still giving signs of life, past the usual time for that stage by half | Says by how much |
| **Stalled** | No sign of life for three heartbeats, or its process or runner is gone | Restarts it once, then tells the author |
| **Not reported** | Nothing was heard | Says so, and logs it as amux's own fault |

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

The owner, 2026-12-26: "there should be a daily budget, that's good, and the system automatically decides where to
allocate based on what's stalled."

**Where the budget goes.** 20 USD a day, reset at midnight in the server's time zone, changed on the switch itself. The next dollar goes to
the slow line where it saves the most waiting: minutes saved for every change behind it, divided by the cost.

- **Only where machines help.** A merge line lets one change through at a time. More runners do nothing for it, so amux
  spends nothing there and names the cause. On the evening measured, that was the worst line.
- **Free places first,** when they answer. A place's record of real answers is part of its score.
- **A fifth is kept back** for changes marked First or High, so a busy morning cannot use it all.
- **At the limit,** work goes on in the places that cost nothing extra, and the page says what more would have bought.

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

## Everything a stage makes is an artifact

A18 and A19 apply here with nothing new to invent. Each thing has one id and carries its owner, versions, grants and where it came from.

| Thing | As an artifact | So it can be reused |
|---|---|---|
| Pipeline definition | Versioned, forked, shared by grant | A team forks "Careful" and keeps getting its updates |
| A stage | Used by name from many pipelines | One better "Browser check" improves every pipeline that uses it (A24) |
| Image | Already above | One image for a gate, a box and a worker |
| Build output | Its hash is its version | Staging, canary and production run the same bytes. Rolling back is picking an earlier version |
| Screenshots, videos, reports | Opened by the viewer that exists (`artifact-embeds.md`) | Shown on the change, the card, in a message or in an App |
| Result | What moved, with its chart | The next worker reads what was learned before it starts |

- **Lineage runs the whole way:** message, change, build, image, release, result, in both directions.
- **Evidence stays evidence.** `artifact-embeds.md` keeps logs and proofs apart from artifacts, and so does this: a log belongs to its
  stage, and a report someone would open again is an artifact.
- **It needs platform step 2** (one id and one permission check). Until then these use the ids they have, and each is listed in the
  migration, so no private store is left behind.

## What GitHub Actions does, and what to take

From three sources on 2026-12-26: GitHub's documentation, the records of 114 of our own runs, and its screens opened on our own
public repository. The screens were read **signed out**: the run list, search, a run, its graph, and a job. Logs, re-run, the form for a
manual run, deployment reviews and metrics need a sign-in, so those rows come from the documentation alone.

### How it works

An **event** starts a **workflow** (a file in the repository), which makes a **run** of **jobs**. A job waits until those
it `needs` are done, then for a runner whose labels match, then does its **steps** in order.

| Part | What GitHub does | For amux |
|---|---|---|
| Status and result | Kept apart: queued, waiting, in progress, completed; then success, failure, cancelled, skipped, timed out | **Take,** and add `unmeasured` |
| Order | `needs` makes a graph. A failed or skipped job skips those after it | **Take** |
| Matrix | One job, many variants, 256 at most, stopping all when one fails unless told otherwise | **Take** for platforms and test shares |
| Concurrency | A named group runs one at a time. By default a new run **cancels** the one waiting; a longer queue of 100 is a choice | Take the name. **Change** the default: keep everyone, in order |
| Runners | Matched by label and group. One-job runners sign off by themselves | **Take.** Boxes join this way |
| No matching runner | The job waits and fails after 24 hours | **Change:** say at once that nothing can take it |
| Environments | Up to 6 reviewers with one approval enough, a wait of up to 30 days, secrets withheld until approved | **Take,** with approval by rule or person |
| Re-run | All, failed only, or one job with those after it, on the same commit, for 30 days, 50 times | **Take.** Each try stays visible |
| Reuse | Workflows call workflows; actions are shared by name | **Take,** pinned by digest. Lockfiles arrived for this on 2026-10-28 |
| Caches | A branch reads its own and main's, never a sibling's. An entry never changes | **Take.** It is the rule our warm builds keep |
| Time limits | 6 hours a job unless set | **Change:** from the stage's own history |
| Where it is written | A file in the change itself | **Change:** the judge comes from the base commit |

**What it does not do:** its pages give no reason for a queued job, only an average queue time; no page describes running a workflow
locally; a manual run needs the file on the default branch first; and a release ends at "deployed", with no word on
whether it worked for people.

### What its screens showed, on our own runs

| Seen | What it teaches |
|---|---|
| A run titled "land 903ce39dfd10-50893-hosted", by a bot | The title has to be the change and the person who asked. Ours have both |
| Five queued runs, one for 18 minutes, each saying only "Queued" | No reason, no place in line, no time left. This is the biggest gap to fill |
| A failed run: 6 errors, each "Process completed with exit code 100" | Eight shards ran and none says which test failed. The top line must be the test and its message |
| The failed run's graph: jobs that need each other in columns, shards folded into one box, times on each | Clear at 17 jobs. **Take** the folding. Our strip opens into this |
| Skipped jobs drawn like the others, "0s" | Fold what did not run into one line that says why |
| "Total duration 50m 54s" with no split | Say how much was waiting and how much was work |
| The same Node warning three times on a green run | Group the same notice and count it |
| Build outputs with size and hash on the run page | **Take.** Ours open in the viewer and link to where they went |
| 30 workflows in the side list, three of them old trials | A list by file name grows for ever. Ours is by change, with pipelines behind it |
| Filters for workflow, event, status, branch and person, a search box, and refresh every 30 s | **Take** the filters, which Pipelines has. Ours updates from events |
| Moving between a job and the run keeps the job list beside you | **Take** |

### Its screens, and ours

| GitHub's screen | Good | Weak | Ours |
|---|---|---|---|
| List of runs | One place, by workflow | One change is several unrelated rows | One row for each change, as now, with its stages as a strip |
| Run page with a graph | The whole shape at a glance; a click opens a job | It ends at deploy, and waiting looks like nothing | The same graph through to the result. Waits drawn to length, with the reason on them |
| Job page | Steps with times. The failed one is already open | You read a log to learn why | The failed step open, with the cause in a sentence and the lines that prove it |
| Log | Groups, line links, download, search | Search covers open steps only | Search everything, in this try and earlier ones |
| Notes and summaries | A step can write a page | Easy to miss | The summary is the top of the change's page |
| Re-run button | All, failed or one | The same machine and size again | The same three, and "in another place" |
| Run by hand | A form made from the declared inputs | Only from the default branch | The same form, for any commit, with a dry run that shows places and cost |
| Review a deployment | Approve or reject with a comment | You approve before any evidence | Approve beside the canary's numbers |
| Metrics | Time, queue time and failures by workflow and runner | Kept away from the runs | On the stage itself, and in Analytics |

### The change page

```
Fix the pricing table on phones          amux-homepage, asked in MSG-...
Written > Checks > Review > Build > Staging > Canary 10% > 50% > Live > Watch > Result
  2m       14m      3m       1m      4m        [now]
Canary at 10%: 61 visitors, 0 page errors (0 before). Next step in 3 h 50 m, decided by amux-homepage.
[Hold] [Roll back] [Go to 50%]

Checks   Modal, amux-land-runner@7536   waited 40 s for a box, ran 13 min   0.09 USD   [Run again v]
```

- **One strip for any number of stages.** Past eight, finished ones fold into a count.
- **Three questions answered at the top:** where is it, why is it waiting, what happens next and when.
- **The editor is the same strip.** Press a stage to set its place, image, command, gate and time limit; press between
  two to add one. A preview runs it on a past change before it is saved. Workers use the same thing as YAML, and
  every save is a version.
- **An existing workflow can be brought in.** `amux pipeline import .github/workflows/x.yml` makes stages from its jobs
  and lists what it could not carry over. GitHub can go on running it, with amux reading the results.

Numbers in the sketch are examples.

## A sandbox, whoever runs it

The owner, 2026-12-27: "amux box = sandbox to run steps or the full pipeline and the amux pipelines understands what to run where".

Amux Box is the one layer every step runs in. A step says what it needs: an image, a size, a time limit, and what proves it done. It
never names a provider. `scripts/amux-box-sandbox.py` holds the contract, and nothing above it knows who is underneath.

| A provider can | Built | Notes |
|---|---|---|
| give a price, start, run, save its files, end | `modal`, `docker` (any machine with Docker, here or over ssh) | |
| all but save | `gcp` (a machine made for the step, deleted after) | |
| all but save, and has no image | `here` (this machine) | For what only it can do. Never picked by itself, since it is no wall |

- **Picked by arithmetic.** `--place auto` takes the cheapest allowed place that ends in time, from what the stage took before, else the
  soonest. `--explain` says every way and why, and runs nothing. `AMUX_BOX_PLACES_ALLOWED` is the list, and a worker or group bound to
  a place goes there and nowhere else.
- **The same checks for every place.** `amux box prove PLACE` asks a real machine the same questions: exit code and output, a megabyte
  in, none of our settings inside, a lost connection, put away and taken up again, ended. A place that has not passed is refused, and
  asked again when its code changes.
- **The step runs on its own inside.** The command writes to a file in the box and whoever asked reads the file, so a dropped
  connection is made again where it stopped. No port and no server to keep.
- **Images are named by what went into them:** the image underneath and the files that name tools and dependencies. A step starts from the
  nearest saved one: the same tools first, then the fewest files changed.
- **Pause and resume.** `--workspace NAME` puts a pipeline's files away when a stage ends and starts the next stage from them. Nothing is
  billed while a stage waits for a person. It belongs to one worker and never becomes an image others start from.
- **Only main writes a shared image.** `--save-image` takes a commit on origin/main with nothing sent beside it, because every land that
  starts from it runs what is inside.

**The first line it serves.** On 2026-12-27 changes had waited 328 hours for a runner in 15 hours and were checked for 64. `amux box pool`
looks at that line, starts a one-check box for each change that waits, up to `--max` and `--usd-day`, and keeps the pool's count equal
to the machines that are up. A box that gets no check in five minutes ends.

**To build:** a stage's own `place`, `image` and size reaching this layer from the pipeline, its box and cost on the change, GitHub's
machines and the GKE pool as places, and Kubernetes and AWS for single steps.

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

**The same tab, projects and flags are used.** No second store is made:

- Each workspace gets one **Pipelines project** in Analytics, made by itself like an App's. Every stage event goes there, so land
  time, waits, cost and pass rate are saved charts anyone can change, share or put on a dashboard.
- A release also writes a mark into **the project of the thing released** (the site or the App), with its version. "Did signups
  move after this?" is a normal question in that project.
- **A stage can wait on any saved chart:** "signups a visitor, at least as good as the old version".
- The Pipelines project holds no message text, code or log lines, only names, times, results and cost.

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

## The proof: real pipelines

The owner, 2026-12-26: "ur evaluation criteria should be 3 pipelines with different gates/steps." The plan is finished when they
all run on the live server, from the first message to the last stage, with no stage closed by hand that a check should close.

| | 1. A change to amux's own screens | 2. The amux homepage, with page analytics | 3. A customer's office work, on sample data |
|---|---|---|---|
| Kind of work | Code | A website | Office work, in an app, a CRM and shared files |
| Stages | Write, checks, review, on main, live, seen working | Write to live, then published, canary, watch, result | Theirs, kept in the private repository. An app, its API, a workbook, an approval and an email |
| Closed by | Git, the land gate, the builder, then a judgment | The same, then the page itself and Analytics | Evidence on file and the right person's yes |
| Hard part | True times, and a second try after a refused gate | Numbers by version, with little traffic | An answer that is nearly evidence, work one piece short, a yes from the wrong person |
| Passes when | Each stage's time is within 5 s of its record, and the card, the page and the board agree | A seeded broken version goes back by itself within 60 s | Every stage closes on evidence, none early, and each keeps what closed it |

**Two more, asked for the same evening:**

| | 4. Building amux for the Mac, off the Mac | 5. Mixpeek's own pipeline |
|---|---|---|
| Machines | GitHub's free Linux machines. It cross-compiles, so no Mac is needed | Mixpeek's runner pool on Google Cloud, in its own account |
| Image and cache | GitHub's image, and the last build, checked by its signature | Mixpeek's runner image, its Python and engine caches |
| Rules only it has | The Mac installs only what GitHub signed, from main | Its customers' planes, its test tiers, its own approvals and budget |
| Today | 61 of 67 deploys used it. 5 of its last 12 builds failed, stopped five to nine minutes into a cold compile, so the Mac compiled those itself | Runs beside amux's and shares nothing with it by design; its baseline is measured before anything moves |
| Passes when | 50 deploys in a row with no compile on the Mac, and push to live under 10 minutes at the median | Its lands run through its own definition, and nothing set for amux changes them, or the other way round |

**Every pipeline is separate.** Its definition holds its own stages, and for each stage the place, the machine's size, the image, the caches it
may read, its time limit and its share of the budget. Two pipelines may share a stage by name, never by accident. Changing one is a new
version of that one alone.

A customer's process is theirs: its stages, its data and its run stay in the private repository, and nothing here describes them.

### The second one in full: a release with a rollout

This is the longest of the three. The pipeline is amux.io's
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
| 10b | Follow along | At every step the worker's status, its card and Pipelines name the same stage within 5 s |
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

**Built so far, 2026-12-26.**

- **Step 0:** a day's limit over every cloud (`amux-box.md`, "Spend"). Measuring it showed about 176 USD on 2026-12-21 under a limit of 50.
- **Step 1, first part:** the stage engine (`amux-core/src/pipeline.rs`), its records and routes (`/api/pipelines/runs`), the pass that
  closes stages on evidence (`pipeline_watch.rs`), `pipeline.*` events, `amux plan`, the stages on Home, worker cards and the worker page,
  and a page for one piece of work with Approve and Decline. A commit begins a pipeline by itself when its worker has none open, so
  every change is followed without anyone asking (`AMUX_PIPELINE_AUTO=0` turns that off). The machines still do not send their own events: for code, the pass reads the
  gate's receipts, `land.log` and the builder's record. Board cards do not follow stages yet.
- **Step 1b, first part:** a scratch worker whose stages are all done closes after three minutes.
- **Step 2:** `amux box image` and `amux box job` (`amux-box.md`, "Jobs and images"). A cold type check of the whole server took 4 minutes and
  0.16 USD on a bare machine.
- **Step 3, first part, switched off:** page errors and each person's version in Analytics, `GET /api/analytics/release?flag=`, and a rollout
  stage that raises a flag's share, puts it back when it breaks for people, and hands too few numbers to the worker
  (`pipeline_rollout.rs`). `AMUX_PIPELINE_ROLLOUT=1` turns it on, after the security review.
- **Step 2b exists from another lane:** the land pool already runs checks on Modal machines.

| Step | Build | Done when |
|---|---|---|
| 0 | Settle the overlap: stop the draft, take the machines lane's `choose`. Set Modal prices; make the daily limit count every provider and refuse an unknown price | A box over the limit is refused on Modal and on Google Cloud |
| 1 | **Stages and events.** The stage model, the events, hooks that carry the change and stage, true start and end times, the new stall rules. Worker status and board read them. The log and lock readers are deleted | On 200 changes, every time is within 5 s of its source and no stage is longer than its total. 50 staged waits and stalls are all named right. A 12-stage pipeline shows the same stage in status, board and Pipelines. amux is killed 100 times in the middle of a change and no stage is lost or done twice |
| 1b | **Stages from the task**, and scratch workers that close on their last stage | On 50 real past tasks a person accepts the stages unchanged on 40. No worker closes with unlanded work, an open question or a running job |
| 2 | The job contract, bare job boxes on Modal, `amux image connect` and `preload` | **Proof steps 1 to 4** |
| 2b | Boxes as GitHub runners in the `amux-land` group, started by hand, 2 at most | **Proof step 4b**; then the line clears faster with two more runners, measured over a day |
| 3 | Page errors, results by version, the rollout controller, the worker's loop | **Proof steps 5 to 11, and the first break** |
| 4 | The four settings, task places, `explain`, the table in Pipelines | Every row of the order above has a test; a customer's work never leaves its place in 1 million random cases |
| 5 | Auto-offload with the daily budget, computed. A week in shadow, then on for Rust tests alone. Google Cloud when its policy allows it | Land time falls inside the budget; it spends nothing on a line machines cannot help; all breaks pass |
| 6 | The meta model, in shadow, then kept or dropped on its numbers | It beats step 5 on 500 replayed lands it was not tuned on, or it is removed |
| 7 | Images made by workers, private registries, scanning, cleanup | A worker makes one, another worker reuses it, and removal of a grant stops it |
| 8 | The change page, the stage editor, import of GitHub workflows, and the three starting pipelines, for amux, Apps and outside repositories | One App and one outside repository each release through "Careful"; five people find why a change waits in under 10 seconds |
| 8b | The missing events for email, files, sheets and signatures, and the first templates outside code | **The month-end above runs from the first message to closed** on a test company, with the "boss" answering late, saying no once, and the workbook changed after a yes |
| 9 | Delete the old switches: `AMUX_LAND_GATE_CI_RUST`, `..._HOSTED_RUST`, `..._LIGHT_HOSTED`, `AMUX_BOX_PLACE` | None is read anywhere; each was mapped to the new settings first |

Steps 4 and 7 can go beside 3 and 5. A security review comes before step 2 runs a change's code in a box or 2b registers a runner, before
step 3 lets a worker raise a share, and before step 7 takes private registries.

## Gaps found on the last pass

Not asked for, and each would hurt later:

1. **Stopping everything.** One "Hold all releases" switch for the workspace. Rollbacks still work while it is on.
2. **Two releases of one thing at once.** A canary has the site or App to itself. The next change waits and says for whom.
3. **Changes to data.** Each such stage names its undo, or says there is none, and then a person approves it.
4. **Secrets for staging.** Each environment has its own, and a stage sees only its environment's.
5. **amux as the thing being released.** If a bad amux version stops the server, the builder outside it must still roll back. It does today, and
   that part stays outside the new system.
6. **Phones.** The change page and its Hold and Roll back buttons are designed for a phone first.
7. **How long things are kept.** Events for a year, heartbeats for a day, logs for 30 days, outputs for as long as a version can be rolled back to.
8. **Telling people.** A person hears about their own release when it is live, held or rolled back, and about nothing in between.

## Scores

Targets are proposals until a baseline on the replayed lands.

| Measure | Now | Target |
|---|---|---|
| Changes marked stuck that are only waiting their turn | at least 21 of 36 | under 1 in 20 |
| Live changes with a stage longer than the total | 61 of 115 | 0 |
| Land time | p50 23 min, p90 127 min | p50 10 min, p90 30 min |
| Longest wait for a runner | about 73 min to clear the line | under 10 min |
| Job start on a preloaded image | not measured | under 60 s |
| Work run outside its allowed places | not measured | 0 |
| Cost of a check, every place | not measured on Modal | known for all, inside the limit |
| Bad releases caught, from 50 seeded | not built | 48, with at most 1 of 50 good ones rolled back |
| Releases whose author wrote a result | not recorded | 9 in 10 |

## Decisions for the owner

1. **The daily budget: decided** (owner, 2026-12-26: "there should be a daily budget, that's good"). It starts at 20 USD,
   inside the existing 50 for all boxes, and the owner changes it on the switch.
2. **GitHub.** If the App cannot register runners, it needs that permission. Step 2b waits on it; nothing else does.
3. **Google Cloud.** Boxes there wait on a policy change that another lane has already asked for. The plan does
   not need it until step 5.

Everything else above is decided and can be changed later.

## Risks

- **A cold Rust build in a box can lose to the line.** The finish-time estimate includes that, so such jobs stay.
  Warm build data in Modal is what makes Rust worth moving, and step 5 measures it.
- **More runners move the wait to the merge line.** Land time is scored from start to finish so this shows.
- **A flag suits changes a page can show two ways.** A change to the whole site needs a split at the web edge,
  which amux.io does not have. Until then such a change goes staging to production with a watch.
- **Rolling back code does not undo data.** "Careful" requires data changes the previous version can still read.
