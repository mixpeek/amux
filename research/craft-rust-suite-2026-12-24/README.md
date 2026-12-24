# Rust open source for each app in the suite, and what to put in Craft first

Owner's ask, 2026-12-24: find an open-source Rust alternative to each of 17 products, pick the
easiest and cleanest to integrate into amux Craft, and make every one work with Yjs so people and
workers can collaborate.

## Answer

**Integrate [BetterOffice](https://github.com/openooxml/betteroffice) first.** It covers Word, Excel
and PowerPoint files, is Apache-2.0, runs in the browser as WebAssembly, ships an MCP server for
workers, and already uses `yrs`, the Rust Yjs library amux runs. It was the only candidate checked
that has Yjs built in and a licence amux can ship.

**Build the HR, CRM and tracking apps as amux records on Yjs.** No Rust project found for those
categories has Yjs. The best ones are whole ERPs that need PostgreSQL and their own login, which
works against "one login, one source of truth". Use them as references for fields and workflows.

## What amux already has

- `yrs` 0.28 on the server and `yjs` in the browser (`api/rt_y.rs`, `rtJoinY` in app.js).
- `doc:<name>` rooms: a saved Yjs document with verified authors, presence and reconnect. A record
  app can use one today.
- `POST /api/doc/edit`: a worker edits a live Markdown file as a named participant.
- The Craft host bridge passes whole files (`<app>:open`, `<app>:save`). It carries no live edits.
  No Yjs, yrs, Automerge or Loro turned up in a code search of WordCraft, GridCraft, DeckCraft or
  PdfCraft. FigCraft has its own collaboration crates.

## Tested: BetterOffice through amux's Yjs version

Two peers opened one file and edited it at the same time. Their updates were merged by `yrs` 0.28.2
(through `pycrdt` 0.14.13), and a third peer joined from the merged state alone. BetterOffice 0.7.1.

| Format | Through `yrs` 0.28.2 | Result |
|---|---|---|
| Word | Pass | All three peers match and hold both edits |
| PowerPoint | Pass | All three peers match and hold both edits |
| Excel | **Fail** | `cell content kind is not an integer` |
| Excel, updates replayed unmerged | Pass | Both edits present |
| Excel, merged by `yjs` 13.6 | Pass | Both edits present |

**Why Excel fails.** BetterOffice stores each cell's type as a BigInt. `yrs` 0.28 has one integer
type, so it writes a small BigInt back as a plain integer, and `any_i64` in BetterOffice's
`authority.rs` accepts only BigInt. Two fixes:

1. In amux: for `.xlsx` rooms, keep the updates as received and replay them to a joiner. This path
   passed. It needs a compaction rule so the log does not grow without limit.
2. In BetterOffice: accept a whole Number in `any_i64`. Small, but untested, and upstream asks
   contributors to sign a licence agreement.

Start with fix 1, since it does not wait on anyone.

**Not tested:** the React editors inside amux, the real `/api/rt` socket, large files, and the
worker MCP server joining a live room. The MCP server edits files and proposals; nothing in its
source connects to a room, so that link is ours to write.

**Known limits.** While people collaborate, Excel files refuse inserting or deleting rows and
columns, and renaming, moving or removing sheets (BetterOffice's collaboration guide). The project
began in July 2026 and one person wrote most of it, so pin a version.

## The 17 categories

"Records" means a table of items with fields and stages, held in a `doc:` room.

| Category | Best Rust open source found | Licence | State | Do this in amux |
|---|---|---|---|---|
| Documentation (Notion) | BetterOffice for files; AppFlowy-Collab for block pages | Apache-2.0; AGPL-3.0 | Active; last push Feb 2026 | **BetterOffice**, beside amux's live Markdown |
| Project management (ClickUp) | kanzo | AGPL-3.0 | Active, SQLite, MCP | Keep the amux board |
| Communication (Slack) | tuwunel (Matrix server) | Apache-2.0 | Active; a separate server and accounts | Channels on amux messages |
| CRM (HubSpot) | ERPForAll `crm`; Macro | MIT or Apache-2.0; AGPL-3.0 | Early; active | Keep the amux CRM |
| Automation (Zapier) | Windmill | AGPL-3.0 plus proprietary parts | Mature | Keep amux schedules and connectors |
| AI assistant (ChatGPT) | None needed | | | Keep amux chat |
| Analytics (Power BI) | MetricCraft | MIT or Apache-2.0 | Pre-alpha, CLI works, web build not done | **Second Craft app**, once its web build ships |
| E-signatures (DocuSign) | signxline; ERPForAll `sign` | Apache-2.0; MIT or Apache-2.0 | signxline cannot sign yet | Watch signxline |
| Scheduling (Calendly) | booking-kit | Apache-2.0 | Early, SQLite, no UI | Use its engine behind amux's calendar |
| Applicant tracking (Lever) | ERPForAll `hr_recruitment`; Plutomi | MIT or Apache-2.0; Apache-2.0 | Early; no push since Apr 2025 | Records |
| HR records (BambooHR) | ERPForAll `hr` | MIT or Apache-2.0 | Early | Records, with restricted access |
| Onboarding (Rippling) | ERPForAll onboarding tasks | MIT or Apache-2.0 | Early | Records plus board cards |
| Payroll (Deel) | ERPForAll `hr_payroll`; payroll-system | MIT or Apache-2.0; MIT | Indonesia rules; Malaysia rules | Connect a provider |
| Performance (Lattice) | None found | | | Records |
| Time tracking (Toggl) | patina | MIT | Active desktop app | Records; patina as a reference |
| Learning (LinkedIn Learning) | oxide-lms | Apache-2.0 | Early alpha, 5 tests | Records plus documents |
| Engagement surveys (Culture Amp) | ERPForAll `survey` | MIT or Apache-2.0 | Early, no Rust tests | Records plus a form |

Projects were found by GitHub and web search, so a small one could be missed. Apart from
BetterOffice, states come from each project's README and source; none was run.

## Where Yjs should not decide

Yjs merges every edit and refuses none. That suits drafts, notes, boards and review text. These need
one server-checked write, with Yjs only for the draft before it:

- a pay run, or any payment
- a signature, and the exact bytes that were signed
- a booked time slot, or two people get the same one
- an approval or a hiring decision
- salary and medical fields, which need per-field access; everyone in a Yjs room receives the whole
  document

## Licences

amux is MIT with the Commons Clause, and its server is one binary. AGPL code (kanzo, Macro,
AppFlowy-Collab, Windmill) should not be linked into it. Running one as a separate program is a
different question; get a lawyer's view before shipping one. This is an engineer's reading.

## Order of work

1. BetterOffice Word editor in Craft, joined to a `file:<path>.docx` room. One saver writes the file
   through `PUT /api/file` with its ETag, as rooms do now. The room needs one shared opening state:
   two peers that each import the same Word file can lose an edit (BetterOffice's hosting guide).
2. PowerPoint on the same adapter, then Excel with the replayed log.
3. A worker edit path into those rooms, so a worker shows up as a named participant.
4. One records app on `doc:` rooms: applicant tracking. HR, onboarding, reviews, time, learning and
   surveys reuse it with different fields.
5. MetricCraft when it has a web build.

## Run the tests again

In a copy of this folder:

```sh
npm i --ignore-scripts @betteroffice/{docx,xlsx,pptx}-native@0.7.1 yjs@13.6.33
python3 -m venv v && v/bin/pip install pycrdt==0.14.13 openpyxl python-docx python-pptx
v/bin/python make_fixtures.py
node docx_merge.cjs; node pptx_merge.cjs; node xlsx_paths.cjs
```

`xlsx_paths.cjs` prints FAIL for the two `yrs` rows. That is the finding above.
