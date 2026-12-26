# Platform audit: how far amux is from multiplayer on shared artifacts

2026-12-26, worker `audit-amux-jqcf`, asked by the owner (MSG-167616). Read from committed code at
`fe611d3f3` by five read-only passes: scale, users' apps, features as data sources, permissions and
attribution, direction against current work. Nothing was load-tested, and capacity figures marked
"est." are arithmetic. Unfixed security findings are held out of this public file and went to the
owner directly. The plan is `docs/design/platform.md`; the rules are `VISION.md` A18 to A22.

## The answer

The direction is right and the parts exist. None of the five journeys that define the goal works
from start to finish through the product today. The blocker they share is one missing thing: a table that lives
outside any single app and is opened through one permission check. The next blocker is identity:
people and workers are not reliably named on every request, so shared state cannot be attributed.

## The five journeys

| Journey | Gets to | First thing that stops it | Smallest change |
|---|---|---|---|
| 1. Open a CRM list in the spreadsheet app and edit it | GridCraft takes CSV from the dashboard | No "open as sheet"; `PATCH /contacts/{id}` has no version check | Load rows with ids, diff on save, patch changed cells with the version read, answer 409 when stale |
| 2. Use a spreadsheet as the database behind an API | A page can read a CSV in its own folder | Route handlers are worker, sql, auth, upload or file; no import | A table part made from a file, with stable row ids and the 1,000-row parser cap lifted |
| 3. Two apps share one table | Each app has its own `page.db` | `open_db` attaches no other database, by design | One store per shared table, reached only through `authorize`; the attach refusal stays |
| 4. Fork an app and keep the same data | HTML can be copied | No fork verb; Craft has one build per app for the whole machine | Page fork mounts the parent's shared tables; Craft fork is a saved view over a table |
| 5. One app calls another app's API | Works between published apps | Private apps have no such call in the page host | A host call checked against a grant naming exact routes, carrying (person, app) |

Journey 3 comes first. Journey 4 and most of journey 1 are built on it. The file import in journey
2 can ship on its own.

## Every feature as a source of artifacts

About 40 kinds of thing a person or worker makes were listed. Files, signatures, booking pages and
saved charts have an address an app can show (`docs/design/artifact-embeds.md`, landing with this
work), read-only.

- **Ids.** Most database records have a stable id. Files, Craft projects, apps and skills are named
  by path or name, so a rename breaks every reference.
- **Versions.** Seven record kinds restore. Posts, skills, social posts and charts are overwritten
  with no earlier copy.
- **Maker.** Bookings, analytics, journal entries and skills do not record who made them.
- **Sharing.** Files, apps, map lists, bookings and signatures have some form of link. CRM records,
  cards, recordings and charts have no per-item sharing.

**Open first:** app tables, files and Craft projects, CRM records, recordings, board cards.
**Closed by default:** the vault, health, location, journal, clipboard, email bodies, private
messages, call transcripts and browser traces. They hold secrets or other people's data. An item of
these opens only by its own grant, and vault values never open at all.

## What breaks as it grows

| Agents or people | What gives first (est.) |
|---|---|
| 2 people in one cloud workspace | Identity between the gateway and the server; live updates arrive late |
| About 100 | Worker lists built by scanning a folder; every write wakes every open dashboard |
| About 1,000 | Terminal polling, dashboard refetches, memory on one host |
| About 10,000 | One database writer for the whole workspace |
| 1,000,000 | Needs many workspaces, one identity across them and a routing layer |

- **One writer, one revision.** Every change queues on one thread and updates one revision row
  (`db/mod.rs`). `amux-history.db` is attached to that same writer, so splitting it out moved bytes
  and added no write capacity. The board's cache tag is that global revision, so any write anywhere
  makes every board refetch.
- **State in one process.** About 595 statics hold locks or lazily built values. Many are harmless
  caches; rooms, locks and rate limits are not. They need sorting into cache, lock or truth before a
  second server process can exist.
- **Backups.** The cloud container's live replication names `amux.db` alone; app databases are
  copied as plain files while in use. The backup list should come from the databases the server
  opens. Separate files for shared tables would inherit this gap.
- **Boxes are separate amux servers.** A box does not share the home server's workers, cards or
  messages, so workers on boxes are not yet one fleet.
- **Membership is narrow.** A member has one scope and one team, so "groups A and B" cannot be said.

## Permissions and attribution

- 24 separate families of code decide access. None takes (principal, artifact, verb). The best base
  for the shared one is `CapabilityPolicy::decide`, fed by `ledger::principal`.
- The ledger records a proven actor and keeps a claimed name apart. State events and versions store
  a claimed name as fact. Three stores can give three answers to "who did this".
- `on_behalf_of` is carried by `doc_edits` and dropped by most other writes.
- There is no made-from or forked-from record anywhere.
- An app's data and its access state share one file; A19 wants them apart.

## Where the work is going

1,977 commits reached main in the last 30 days, sorted by commit scope (one label each, no diffs
read):

| Theme | Share |
|---|---|
| Worker harness, board, chat, dashboard | 29% |
| Land gate and CI | 18% |
| Dictation, phone, personal tools | 10% |
| Multiplayer, identity, cloud, security | 10% |
| Docs and marketing | 9% |
| CRM, outbound, social | 9% |
| Platform, apps, artifacts, files | 6% |
| Craft | 2% |
| Other | 6% |

The platform goal has about 18% of the commits when multiplayer and Craft are counted in. The goal
was written down on 2026-12-25, so this is the starting line to compare against.

## Conflicts between documents

- `apps-cicd.md` allows install scripts and a shared-kernel sandbox; `platform.md` rules out both.
- `apps-platform.md` keeps tables inside each app; A18 has them shared.
- `artifacts.md` defines an artifact as a file with certain extensions; A1 and A18 are wider.
- "Fork" meant two things, a view on live data and a copy. A20 now names both.
- `rmux.md` says there is no way to switch it off; A11 asks for one.
- `platform.md` said app pipelines and Craft pins did not exist. Both now do; corrected with this audit.

## Parts of the goal with no design or no owner

Cross-workspace identity and grants (bullets only), capacity targets and a load test, the CRM on
shared tables, lineage, connectors to outside data such as Databricks, the runner for apps with
their own code, and stage 6 (learning from use).

## Order

1. The security findings sent to the owner, before app access widens.
2. Identity: every request names its person and worker, proven, through the cloud gateway too.
3. The shared table store and `authorize` (in review by its lane). Journey 3 is its acceptance test.
4. Journeys 1, 2 and 4 on top of it, the CRM and GridCraft first.
5. Topics instead of one global revision, then a writer per domain.
6. Capacity targets with a load test at 100, 1,000 and 10,000 simulated workers.

## Not checked

Live behaviour and load, real usage per surface, the vault's code, the photo library's internals,
native apps, most design docs in full, and work not yet on main, the shared-table design among it.
