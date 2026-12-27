# Pipelines and Boxes: one screen design

Asked by the owner, 2026-12-27: "redesign the pipelines ux around this all too (as well as the boxes ux)". It draws what
`pipeline-placement.md` ("A sandbox, whoever runs it") builds. Vision: A2, A5, A10, A17, A24, A25.

A pipeline is work as stages. A sandbox is where a stage runs. So the two screens are the same facts from two sides: Pipelines
answers "where is my work and why is it waiting", Boxes answers "what is running, for whom, and what does it cost". Each links to the
other at the stage. Neither keeps a record of its own.

## What is wrong today

| Seen | Why it fails |
|---|---|
| Eight tabs on Pipelines: Upcoming, Released, By message, Overview, Changes, Speed, Spend, System | Four of them list the same changes. The reason a line is slow is in System, away from the changes it holds up |
| A row says "On the pool" while 25 changes wait for 2 runners | It names the place and never the cause, the place in line or what would help |
| A place is "Google, Hetzner, GitHub, this Mac" | A sandbox reads "Unknown". The provider is shown and the image, size and cost are not |
| A stage set out with `amux plan` opens in a dialog, a change opens as a page | Two views of one thing |
| Boxes lists whole machines only | A stage's box lives for minutes and never shows. Its receipt is where its cost goes to hide |
| Images and places have no screen | They exist only as commands |

## Pipelines: three tabs

```
Pipelines    [ Work ]  [ Lines ]  [ Results ]                     search   filters
```

| Tab | Takes in | Answers |
|---|---|---|
| **Work** | Upcoming, Released, By message, Changes | Where is each piece of work, and why is it waiting? |
| **Lines** | System, and the bottleneck line of Overview | What is slow, and what is amux doing about it? |
| **Results** | Overview, Speed, Spend | Are we getting faster, and at what cost? |

Released, by message and by phase are filters on Work. Old addresses open the tab that took them in.

### Work

One row for any piece of work, code or not. Those that need you are first, then what moves, then what is done today.

```
Fix the pricing table on phones                                             On track
amux-homepage · MSG-...            ■■■■□□□□□  Checks, 3 min so far on Modal

Month-end for November                                                      Needs you
books                              ■■■□□□     You approve the workbook        [Approve]

Two boxes share one login                                                   Waiting
amux-cloud                         ■■□□□□□    12th of 25 for a machine, about 40 min. 4 boxes are starting
```

The third line is always a sentence with a cause: a place in a line and how long, a person, a worker, something outside, or a time.
"Queued" alone is never shown.

### One piece of work: a page

The same page for a change and for work set out with `amux plan`. The dialog goes.

```
Fix the pricing table on phones                    amux-homepage, asked in MSG-...
Written ── Checks ── Review ── Merge ── Live ── Canary 10% ── Result
  2m        [now]
Running on Modal for 3 min. Usually takes 5. Next: Review.

 Checks                                                       Under way
 Sandbox   Modal, 8 CPU, land-warm (built from main 12 min ago)    [Open box]
 Time      waited 20 s, started in 9 s, running 3 min
 Cost      0.06 USD so far
 Why here  cheapest that ends within 10 min. GitHub: 25 min line. Google Cloud: has not passed its checks
 Output    live, the last lines                               [Full log]

 Review    done, 3 min     Merge    next     ...
```

- **Three answers on top:** where it is, how long that usually takes, what is next.
- **The stage it is at is open.** The rest are one line each and open on a press. Past eight, finished ones fold.
- **Why here** is `--explain` in words: the ways considered, and why each was not taken.
- **Run again** offers the same place or another. **Move** is offered only while it waits.
- Commit, files, reviews, tries and related releases stay, closed, under one "Details".

### Changing where a stage runs

Press a stage's Sandbox row. One sheet, the same on a phone:

```
Checks run in     ( Auto )  Modal   Google Cloud   This Mac   Any...
  Auto picks the cheapest that ends within  [ 10 min ]
Image             land-warm            built from main 12 min ago
Size              ( Auto )  S  M  L  XL
For               ( this stage )  this pipeline  this worker  the group
Now it would run on Modal, L: about 5 min, 0.14 USD
```

The last line is computed as you choose. A place that is not allowed or not proved is listed, greyed, with its reason. A worker bound to
a customer's place sees that place alone.

### Lines

Where work waits, worst first, with the cause and the remedy on one row.

```
Auto-offload  [ on ]    today 3.40 of 20 USD

Checks        25 waiting, oldest 5 h      2 standing + 4 boxes       Clears in about 50 min
              Too few machines. Boxes help here, 4 are up.
Merge          3 waiting, oldest 6 min    one at a time              Clears in about 9 min
              More machines do not help a line that lets one through.
```

Press a line for the work in it, in order, and for the machines serving it. A standing machine and a box are drawn alike.

### Results

Time from asked to live with waiting and work apart, cost for each piece of work that landed, and the same by stage, place and
image. One chart a question. This is the score the hill-climb is judged by.

## Boxes: three tabs

```
Boxes    [ Running ]  [ Images ]  [ Places ]        3.40 of 50 USD today        [ New box ]
```

### Running

Whole machines and stages' sandboxes in one list, since both are boxes, with a filter for each. Stages for the same line fold into one row,
so forty short boxes never bury the one a person is using.

```
gpu-label-run          whole machine · mxp-presales     Google Cloud, 16 CPU    4 h left     1.31 USD
Checks  x4             stages · 4 workers               Modal, 8 CPU            2 to 6 min   0.31 USD   v
   Two boxes share one login · amux-cloud               running tests, 3 min                 0.09
```

A box's page is the one already built (Overview, Metrics, Logs, Terminal, Network, Snapshots). A stage's box adds one row on
top, "Checks, for Two boxes share one login", which opens the pipeline at that stage. It opens on Logs. After it ends the page stays,
as its receipt and log.

### Images

What a step can start from: name, what it was made from, how old, where it is ready, how fast a box starts from it, and which stages use it.
Actions: connect one, make it ready in a place, remove one that nothing uses. An image saved from main says which commit. A pipeline's
own files put away between stages are listed under that pipeline and not here.

### Places

Each provider with the checks it passed, when, how fast it starts, today's spend, and who may use it.

```
Modal            ready        starts in 9 s      3.40 USD today     everyone
Google Cloud     not ready    1 of 8 checks failed: a megabyte sent in did not arrive       [Check again]
This Mac         ready        for Mac builds. Never picked by itself, it is no wall
```

Add a place: a provider, the settings it needs, then its checks run and it is ready or says why not. Credentials stay where they are kept now.

## Shared parts (A24)

| Part | Used on |
|---|---|
| Stage strip (exists) | Work rows, worker card, worker page, Home, a board card |
| Why it waits, one sentence from the server | the same, and Lines |
| Sandbox row: provider, size, image, time, cost | a stage, Boxes, a line's machines |
| Where-it-runs sheet | a stage, a pipeline, the Scope tab |

The sentence and the sandbox row are made once, by the server, so two screens never disagree.

## On a phone

Every row is a title, a strip and the sentence. Tabs are three words and fit. The page's stages stack. The sheet is full height. Nothing
scrolls sideways.

## Order

1. The sandbox on a stage: place, size, image, start time, cost, link to its box and the reason it went there.
2. The sentence with a cause, on every surface that has the strip.
3. Work, Lines and Results in place of the eight tabs, with old addresses kept.
4. Boxes: stages in the list, then Images and Places. This follows `modal-account-ethangsteininger-ee9p`'s box page, which is waiting
   to land and is kept as it is.
5. The where-it-runs sheet.

**Done when**, on a phone and a desktop: from a waiting row a person can say in five seconds what it waits for; from any stage they reach its
box, and from any box its stage, in one press; and no screen shows "Unknown" or "Queued" with no cause.
