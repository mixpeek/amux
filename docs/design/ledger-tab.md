# The Ledger tab

Owner, 2026-12-25: one place where an executive can answer, for anything that happened in amux,
who did it, on whose authority, based on what, and what it produced, with hundreds of agents and
people working at once.

Vision: A1, A4, A5, A10, A11, A12, A13, A15, A16.

## What was already here

The record itself. `_amux_ledger` is append-only and hash-chained, its head is signed every hour,
and it already has legal hold, erasure of a person that keeps the chain valid, trace ids and an
export. It had no screen, and it was not readable by someone who does not know amux: on
2026-12-25 it held 5.47 million rows (39 days), and in a 42-hour sample 74% were the policy
engine saying "allowed".

So this adds reading, not a second record (A10, A12).

## Decisions

These were left open in the request. Each is one place in the code if it needs to change.

**An outcome** is one thing that was finished, or is waiting to be, that someone other than the
worker who made it can see or rely on: a message sent outside, an email, a post, a phone call, a
published page, a spend or permission granted, code merged, a finished task. Each kind already has
one table or log that owns it, and `ledger_outcomes.rs` reads those.

**Contribution** is three counts shown side by side: actions, decisions, requests. There is no
percentage and no blended score. One approval and two hundred file edits are different things, and
a formula that adds them says something nobody can defend. The counts are facts from the record,
so a formula can be added later without collecting anything new. They are not a basis for paying
or licensing anyone.

**Human sign-off** is measured over outcomes that left amux (messages, emails, posts, calls,
pages, spending). A person's decision counts; a standing approval is reported separately as a
rule; a worker's own approval, or the owner's credential used by a worker, counts as neither.

**Identity** has three levels everywhere: proven by the server, named without proof, nobody named.
The tab never shows a name as proof when it is a claim.

**Retention** did not change. The ledger keeps a year (`AMUX_LEDGER_RETAIN_DAYS`). The working
copies its rows point to keep less, 14 days for a request and its answer. When one has aged out
the step says so; the row and its hash stay. Erasing a person also takes them out of the totals.

## The graph

Owner, 2026-12-25, with a picture of Wiz's attack-path graph: "a large scale version of this ...
massive traces that allows users to click and follow and troubleshoot, each one with the ability to
inspect/Q&A using the meta model on the workspace".

An outcome opens as a graph, left to right: what asked for it, each step, what came of it. The
steps that led to the outcome are drawn bold. The List view has the same story as text.

**Sizes.** The largest recent requests held 641 ledger rows and 1,617 tool records. So the browser
never gets a whole trace:

- The server builds the tree and folds steps under one parent by the same actor, of the same kind
  and with the same result into one counted node. Opening it brings 60 at a time. Tool calls are
  counted in SQL and read 50 at a time.
- What led to the outcome is always open. "Show problems" opens the way to each stopped or failed
  step. A closed node says how many are inside it.
- A canvas draws only what is on screen, and drops words and icons as it zooms out. Steps with
  nothing after them are packed into a block with one edge. With 4,000 nodes open, on a machine at
  load 105, layout took 5 ms and a frame 0.6 to 1.4 ms (9 ms at the 95th percentile).

Why not a library: a published comparison found every browser technology slowing past about 400
nodes (<https://mt.inf.tu-dresden.de/cnt/uploads/Horak-2018-Graph-Performance-Poster.pdf>), so what
matters is sending fewer. yFiles gives the same advice, clusters and detail by zoom
(<https://docs.yworks.com/yfiles-html/dguide/large_graph_performance/>), and Perfetto keeps the
trace in a query engine beside the page (<https://perfetto.dev/docs/visualization/large-traces>).

**An edge says how it is known.** Solid: the record names the parent. For a worker's own calls
that parent is the last message it was given, and the panel says so. Dashed: next in time on the
same item, and nothing more.

**Asking.** `POST /api/ledger/ask` sends the steps nearest the chosen one, its evidence and the
question to the workspace's helper model (Settings, `AMUX_HELPER_MODEL`), the one Messages > Ask
uses. The answer cites steps by number and each number opens that step. A reader's question is
answered only from what that reader may see. Asking writes a `ledger.ask` row.

## How it stays fast

- `runtime_jobs/ledger_rollup.rs` counts new rows every 15 seconds into one row per hour, actor,
  kind, trust and result. The rows are read and counted off the writer. The first run works back
  through the kept ledger 10,000 rows a tick, and the screen says how far back it has got.
- A repair that renumbers the ledger (`scripts/ledger-rejoin.py`) ends with a `ledger.rejoined` row.
  The counter clears its totals when it meets one and counts again.
- A task's create cannot name the task, which has no id yet. The story ties the two by the revision
  that the request receipt and the state journal both keep. A move with no such match stays in the
  story without a record to open.
- Refused rows are noted in a short list, so "what was stopped" never scans the ledger.
- The Actions list walks an index newest first, reads a bounded number of rows a page, and says
  how far back it looked.
- "Allowed" receipts and housekeeping (hooks reporting, a screen saving its layout) are counted as
  automatic checks and left out of lists unless asked for.

## Who sees what

| Reader | Sees |
|---|---|
| Owner, admin, auditor, global member | everything, and may download a package |
| Member with a group or worker grant | those workers; steps by others keep their place without details |
| A request that names a worker | that worker, and no message text |

Opening any page writes a `ledger.view` row, at most one per reader and page in ten minutes. A
package always writes `ledger.package`.

## The audit package

A zip with a page to read, the exact rows with every value their hashes were made from, the
evidence, the newest signed checkpoint, a manifest signed by this host, and `verify.py`, which
needs only Python (and openssl for signatures). It proves the rows are as they were sealed and
that this server made the package. It does not prove that no row was left out; its README says so
and names the check that does.

## Known limits

- The record starts 2026-11-16, and which person decided is reliable from 2026-12-23.
- In the 24 hours before this was written, 57% of commands were fully attributed. The tab shows that number; raising it means fixing callers, listed by `GET /api/audit/coverage`.
- Browser steps are not tied to a request chain. A story shows them as "around the same time" and
  does not count them.
- Code pushed straight to a branch, outside the merge queue, is not an outcome here.
- Contribution does not measure how much of a text each person wrote.

## What others do

- W3C PROV names the shape used here: an activity, the agent responsible, `actedOnBehalfOf` for
  delegation and `wasDerivedFrom` for lineage. OpenTelemetry supplies the trace and span ids that
  carry it, which amux already had. A survey of agent provenance: <https://arxiv.org/abs/2606.04990>.
- Microsoft Entra logs agent sign-ins beside people's, under the identity they came from:
  <https://learn.microsoft.com/en-us/graph/api/resources/agentid-platform-overview>.
- WorkOS argues an audit log is first really read during an incident, so it is built for
  investigating (<https://workos.com/blog/audit-logs-are-a-product-feature>). That is why every
  tile opens a filtered list.
- Verifiable logs give an outsider something to check without trusting the server
  (<https://research.swtch.com/tlog>). A Merkle tree over the ledger would let a package prove
  inclusion by itself. It is the natural next step and needs a new checkpoint format.
