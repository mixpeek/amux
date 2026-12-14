# The Box screen: proposal

Owner, 2026-12-14: "propose a new ux for the amux box screen make it clean and comprehensive for
what we need to do/monitor/manage and open as an amux window". Status: proposal, not built.

A box is a whole amux (an amux.io/start server in your own cloud, without the workers). So the
screen is two things: a **fleet view** of every box (what runs, what it costs, what needs you), and
**the box itself**, opened as a full amux in its own window or inside the tab.

It reuses what amux already has: worker cards for the list, the peek header for the open box,
`.modal-overlay > .modal` for New box, the shared file view for Files, and the Outbound-style
state pills. Nothing new is invented that a worker card or a peek already does.

## 1. Fleet view (the tab)

One row of controls on top, the list below. On a phone the controls scroll sideways in that one row.

```
┌ Boxes ──────────────────────────────────────────────────────────────────────────────┐
│ [+ New box]  [All groups ▾] [All workers ▾] [Running ▾]        $24.57/day of $50 cap │
├──────────────────────────────────────────────────────────────────────────────────────┤
│ NEEDS YOU (1)                                                                        │
│ ● box-mxp-presales-70f04d   spot reclaimed 12:41, results saved   [Resume] [End]     │
├──────────────────────────────────────────────────────────────────────────────────────┤
│ RUNNING (3)                                                                          │
│ ┌──────────────────────────────────────────────────────────────────────────────────┐ │
│ │ ● box-mxp-tubescience-565c15         mxp-tubescience · customers                 │ │
│ │ StratRat on Mixpeek in production, verified                                     │ │
│ │ n2-standard-16 · on-demand · us-east1-b       $0.97/h · $11.40 so far           │ │
│ │ ████████████████████░░░░░░  20 h 57 m left        idle stop: active 2 min ago   │ │
│ │ ✓ ready  ✓ private  ✓ claude 8/8  ✓ codex  ✓ gemini  ✗ grok   grants: 3        │ │
│ │ [Open] [Open in window] [Files] [Extend] [Stop]                                 │ │
│ └──────────────────────────────────────────────────────────────────────────────────┘ │
│ ...                                                                                  │
├──────────────────────────────────────────────────────────────────────────────────────┤
│ ENDED (last 7 days)  12 boxes · 41.2 h · $18.90      [Receipts]                      │
└──────────────────────────────────────────────────────────────────────────────────────┘
```

What each card answers at a glance:

| Line | Answers |
|---|---|
| Goal, owner, group | what is this for, whose is it |
| Machine, capacity mode, zone, $/h, $ so far | what it costs right now |
| Time bar, idle state | when it ends, and whether idle stop is about to fire (and what idle means: no login session and load under 0.3 for 30 min, shown on hover) |
| Health chips | ready (`/_door/status`), private (verify's network checks), each provider signed in. A red chip opens the failing check |
| Grants count | what it can reach (expands to `secret:X`, `github:org/repo:push`, buckets) |
| Actions | Open (in the tab), Open in window, Files, Extend TTL, Stop |

**Needs you** sits on top and only appears when something is waiting: a reclaimed box with saved
results, a failed provisioning step (with Resume), a token that could not renew, cost about to cross
the cap. Each says what happened and what the button does.

**Spend** on the top row: today's rate against the fleet cap (`AMUX_BOX_FLEET_USD_DAY_MAX`), and it
links to Receipts.

## 2. The box itself

**Open** replaces the list with the box's full amux, inside the tab, under one slim header. **Open in
window** gives it its own window: on the Mac a new Amux window (a workspace tab like any server in
Connections), in a browser a new tab, on iPhone a full-screen sheet. In every case it is the box's
own amux through its door, over the IAP tunnel, behind this server's sign-in.

```
┌ ← Boxes   box-mxp-tubescience-565c15 ● ready   20 h 57 m · $11.40   [Files] [⋯] ─────┐
│                                                                                      │
│                 the box's own amux: its workers, terminals, board, files             │
│                                                                                      │
└──────────────────────────────────────────────────────────────────────────────────────┘
```

The header stays one row: back, name and health dot, time and cost, Files, and a `⋯` menu with
Extend, Verify, Run command, Copy ssh, Stop. The box's own UI keeps the rest of the screen.

## 3. New box

A modal (the shared `.modal`), one screen, with the price updating as you choose.

```
┌ New box ─────────────────────────────────────────────────────┐
│ Goal        [ Label 20k articles with Qwen3-8B             ] │
│ Done when   [ test -f ~/out/labels.parquet                 ] │
│ Size        (S) (M) (L) (GPU L4) (custom ▾)                  │
│ Capacity    (Spot, retry then on-demand) (On-demand) (Keep)  │
│ Ends after  [ 4 h ▾ ]   and when "done when" passes          │
│ Bring       + Folder  + Repo  + Secret  + GitHub access      │
│             ~/Dev/primis/data  → ~/data   2.1 GB via bucket  │
│             mixpeek/mixpeek:push                             │
│ Owner       [ mxp-presales ▾ ]                               │
│ ──────────────────────────────────────────────────────────── │
│ $0.85/h spot · at most $3.40 · fleet $28.97/day of $50       │
│                                   [Cancel]  [Start box]      │
└──────────────────────────────────────────────────────────────┘
```

Choosing a GPU size picks a GPU image. "Keep" means a persistent disk that survives the machine,
still with a TTL. Every mode ends on its own: the TTL is enforced by the cloud.

## 4. Box detail (from Files or the card)

Tabs in one row: **Overview** (the card, larger, with provisioning steps and verify checks, each
pass or fail with its reason), **Files** (the shared file view on the box's home, with Send folder
and Pull), **Grants** (each grant, what it reaches, when it ends), **Activity** (the box's
verdict lines: provisioned, renewed, reclaimed, resumed, ended), **Receipt** (after it ends).

## 5. What has to exist first

| Needed | State |
|---|---|
| Open in tab / window through the door | in progress (the Box tab helper) |
| Health chips | `amux box verify` has every check; needs a JSON field per chip |
| Needs-you items | reclaim detection and resume are not built (spot recovery is the next box work item) |
| Capacity modes and GPU sizes | not built (mxp-presales feedback) |
| Files tab | `--dir` and `pull` exist; the file view needs a box root hook |
| Spend line | receipts and quotes exist; a fleet total endpoint is small |

Proposed order: Open (in progress), then the card and header, then New box, then Needs-you with
spot recovery, then the detail tabs.
