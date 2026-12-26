# amux as a platform: every artifact, usable anywhere

Status: audit and direction, 2026-12-25. Owner: `amux-platform`. Asked by the owner the same
evening, with a voice note (`~/Vault/Recordings/2026-12-25_19-41-18_nmy3p1q0j8ul0.md`).
Security model reviewed by `mixpeek-security` the same evening (section "Security model"). VISION.md carries
the invariants this doc argues for (A18 to A22); this doc holds the evidence and the plan.

## The ask

The owner, 2026-12-25:

> Our goal is multiplayer (100s, 1000s, 1m agents working with humans) ... multiplayer servers
> and shared state, attribution etc. We also want users to be able to create apps, with dbs and
> apis ... embedded in apps like craft apps. Like excel. So a user can use excel but configure it
> for themselves, like fork it and use the same db ... every artifact can be used anywhere (with
> granular permissions, attribution, lineage, version history, forking, etc.)

> amux pipelines should work with users' constructed apps / local git, similarly posthog /
> analytics -> app (and connect your own external sites).

> They need to be super secure external apps ... robust and secure ... Goal is everything is
> composable across the platform and it can all be used anywhere, so we have a truly fluid
> application experience for every knowledge worker on the planet regardless of the app they use,
> and it learns/evolves as they use it.

The voice note gives the shape. One database serves two kinds of app at once: a flexible "VM"
where people build their own applications, and fixed, opinionated applications (Craft, the CRM,
a bespoke deployment). Because both sit on the same state, the APIs extend, and work moves
between them. Some people use spreadsheets as databases, some use a database, some hook up
Databricks; each has an opinion and none is the one right answer. The right answer is one the
customer reached and understands, so they can own and change it themselves. The comparison it
draws: chat is the VM, "Claude for finance" is the opinionated app distilled from watching how
people use chat, and a teammate on each shares the same state.

## Audit: what amux has today

A second, wider audit is `docs/audits/2026-12-26-platform-audit.md`.

Measured on origin/main `fe4555864`. Each row is a piece the vision needs, how far it gets, and
the gap.

| Piece | Where today | Gets to | Gap |
|---|---|---|---|
| Page apps (HTML + worker + SQLite) | `api/pages.rs`, `~/.amux/pages/<n>/page.db` | An app with its own data, a worker backend, a sandboxed opaque-origin frame | **Sealed silo by design.** A page connection refuses `ATTACH` (test `a_page_statement_cannot_attach_another_database`), so no other app, Grid or the CRM can use its tables |
| Worker-backed page APIs | `api/page_api.rs`, `routes.json` | External HTTP callers, API keys on `/pub/<id>/api/` | The API is per page; it cannot expose or join another artifact's data |
| App "parts" (DB+API, sign-in, files, AI, analytics) | in flight, `apps-experience-km89`; `0e57e760a` app users and domains | One-press backend for an app | Tables are created inside the app; nothing yet makes them artifacts other apps mount |
| Craft apps (16 Rust apps, Grid/Word/Deck/Film...) | `api/tools.rs`, `tools/registry.json`, `docs/design/external-tools.md` | Open a file in a real app, save back with an ETag, workers drive them over MCP | **Whole-file bridge** (`<app>:open`/`<app>:save`). No live edits, no table binding: GridCraft cannot sit on an amux table |
| Live collaboration | `api/rt_y.rs` (yrs), `doc:` and `file:*.md` rooms, `POST /api/doc/edit` | Verified authors, presence, server-held merge for Markdown and app docs | Craft apps do not join rooms; xlsx merge fails through yrs 0.28 (`research/craft-rust-suite-2026-12-24`) |
| Versions | `docs/design/universal-versioning.md`, `/api/versions`, `/api/record-versions` | Every file write and most record writes keep a restorable, attributed version | No fork: a version is a point in one line of history, never a new branch someone else owns |
| Artifacts index | `api/artifacts.rs` | A gallery of files workers made | A listing by extension and folder; no identity, grants or lineage |
| Attribution and provenance | ledger, `_amux_state_events.actor`, commit trailers, decision record, turn capture | Who did what, for whom, from which request | Keyed to actions and records, not to artifacts. "Who made this table and what was it derived from" has no single answer |
| Permissions | groups, roles, scoped members, `grants.rs`, `mention_grants.rs`, `customer_isolation.rs` | Who may reach which worker, folder or route | No per-artifact grant. Access is decided by route and worker, so "share this sheet read-only with Dana" cannot be said |
| Analytics | `api/analytics/`, `/pub/t/a.js`, PostHog-compatible intake | PostHog's core for the owner's sites | Wiring an app or an outside site is manual; not every app gets it by default |
| Pipelines | `amux land`, land gate, builder, deploy-wake | amux itself goes intent to verified-live | An App linked to a git repository now has a gate, release and rollback (`apps-cicd.md`, built by `amux-cicd`). No model review in its land, and its sandbox is weaker than rule 5 below |
| Multiplayer servers | cloud: one container per workspace behind `gateway.py`, Litestream to R2 | Many workspaces, each single-tenant | One server and one SQLite (`amux.db` is 25 GB on this Mac) per workspace. No identity across workspaces, no sharing across them, no horizontal rooms |

What the audit says in one line: amux has every ingredient (versions, rooms, ledger, grants,
apps, Craft, analytics, land) and keys each one to its own feature. The platform needs them keyed
to one thing, the artifact.

## The model

### An artifact is the unit

Anything a person or worker makes is an artifact: a file, a table, a document, a sheet, a deck, a
video project, an app, an API, a dashboard, a CRM list, a recording. Each has:

1. **One permanent, opaque id**, with paths as aliases. `table:acme/repairs.jobs` or
   `file:acme/decks/q1.pptx` is a name people use and resolves to the id; a rename or move changes
   the alias, never the id. Grants, lineage, versions and ledger rows key to the id, so they
   survive a rename, and names people typed stay out of append-only rows that erasure would have
   to reach (`audit-our-dn7b`, 2026-12-25). Today's per-feature keys (`page:<n>`, `task:<id>`,
   `file:<path>`) become aliases of it. No new store: the id names what is already in the
   filesystem or the database (A1, A10).
2. **Grants**: who may read, write, fork, share, run or call it, decided by one function (A14).
   A person, a worker, an app and an API key are principals, and a request carries the whole
   chain acting: (person, worker, app), with the effective right the intersection of all of them.
   That needs the requesting person on every worker call. Today `ledger::principal` drops
   `on_behalf_of` for a proven worker; `doc_edits` already carries it and is the pattern to copy.
   In the 24 hours to 18:38 on 2026-12-25, 42% of commands had no proven actor.
3. **Attribution**: every change names its actor, through the ledger and state events that
   already exist.
4. **Lineage**: what it was made from (inputs, the request, the parent it was forked from) and
   what was made from it.
5. **Versions**: the universal versioning store, already built.
6. **Forks**: a new artifact whose parent is a version of another. A fork can take the code and
   keep the data (my own Grid view over the team's table), or take both (my own copy).
7. **Live state**: a Yjs room (`rt_y.rs`) when more than one party edits at once.

### Shared tables, decided

Decided 2026-12-25 for `apps-experience-km89`'s table artifacts, after `add-amux-vw8e` found what
GridCraft would need:

- **No silent last write.** Every row carries a version; a change sends the version it read and
  is applied only if the row is unchanged, else the server answers 409 with the current row. Live
  cell edits in a room merge through Yjs and write through with versions.
- **Stable row keys.** A row has a permanent key, never reused, that survives sorting, filtering
  and edits.
- **Pushed changes, re-authorized per listener.** Every committed write is pushed over SSE, and
  the server asks `authorize` again for each listener and each change, so nobody learns of a row
  they may not see. A realtime room for live cell edits is limited to principals who may read
  every row in it.
- **A claimed person is a label, never a proof.** A worker's `on_behalf_of` comes from a file the
  worker can write, so it only narrows. A person counts as proven only from a human proof or a
  token that person minted, and a token records whether its person was proven. (`mixpeek-security`
  found the first build widening on it and held the land until fixed, 2026-12-25.)
- **Files from the start.** `authorize` and the id registry accept `file:` beside `table:` in the
  first commit, because Craft opens files by id.

### Apps are views over artifacts

The voice note's point, as a rule: a table is held once, and any number of apps open it. A page
app, GridCraft, the CRM view, a worker, an external API caller and a Databricks connector all
read and write `table:acme/repairs.jobs` through the same grants. So:

- **Flexible and fixed apps share state.** A person on the CRM and a person on Grid see the same
  rows. An app's backend part (`apps-experience-km89`) creates an artifact, which the app mounts;
  it does not hide a table inside the app.
- **Configure by forking.** "Excel, configured for me" is a fork of the Grid app's view with the
  data mount unchanged. The fork's lineage says where it came from, and its owner can pull the
  parent's later changes.
- **The customer owns the outcome.** Every opinionated app is inspectable: its tables, its
  queries, its worker contract. Anyone with the grant can open it, change it or fork it. Nothing
  is a black box that only amux can maintain.
- **Craft apps bind to artifacts, then to rooms.** Step one, the whole-file bridge reads and
  writes by artifact id with grants. Step two, GridCraft binds to a table artifact (rows in, cell
  edits out). Step three, Craft documents join `rt_y` rooms so people and workers edit live.
- **An expert's work travels.** A video editor's FilmCraft project is an artifact. An app embeds
  it, an API renders it with new inputs, a worker forks it into fifty variants, and every use
  links back to the expert's original in its lineage.

### It learns as people use it

Much of each use is captured today (decision record, turn capture, state events), with gaps:
isolated workers are excluded by the owner's choice, and on 2026-12-25 `decision_records` held 38
rows, 30 of them cancelled social posts with no proven decider. Capture starts in stage 1, since a
missed record cannot be made later: every decision record, outcome and turn capture names the
artifact id and version it concerns, so an outcome attaches to the thing it judged. Consent needs
an artifact rule too: whether a fork, or a share into another workspace, inherits the parent's
training consent (recorded per decision today, and not backdatable). Applied to artifacts, the
record shows how people actually use a flexible app, and workers propose the
opinionated app that serves it, the way the voice note describes chat leading to "Claude for
finance". A proposal is a fork with lineage back to the usage that motivated it, so the owner can
see why it exists and adopt or drop it. A proposed fork carries a measured result: both versions
replayed from the same starting states (replay landed as `db72823b1`), scored against what
actually happened afterwards, on cases held out from the proposal. The sandboxed runner and grader
are not built yet.

## Security model (reviewed by `mixpeek-security`, 2026-12-25)

User apps run code amux did not write, are reached by strangers on the internet, and share data
with each other. One weak app must not become a path to another app's data, the owner's workers,
the vault or the machine. The first draft had ten points; `mixpeek-security` reviewed it the same
evening and this section is the result.

### The rules

1. **A principal is the pair (person, app).** The effective right is the intersection of the
   app's grant and the person's own rights, so an app with a broad grant cannot act for a visitor
   beyond that visitor's rights (no confused deputy). An app's code never holds the owner's
   session.
2. **One decision function, deny by default.** Every read and write of an artifact, from every
   surface (dashboard, page host, page API, Craft bridge, MCP, CLI, public API), goes through one
   `authorize(principal, artifact, verb)`, which fails closed on any error. A land-time check
   (a lint, or a store type only `authorize` can produce) refuses a handler that reaches a store
   any other way, so the rule cannot rot. A property test holds `authorize` to the formal model
   (`docs/design/formal-policy.md`) in CI.
3. **Tokens are server-side, short and bound.** A token is bound to an app id and audience,
   lives minutes, refreshes from the app's identity, and never appears in a URL or a log. Read is
   the only grant offered first; write, share and fork are off by default. Attenuation is a server
   call that mints a narrower child linked to its parent, so revoking the parent revokes the child
   and the kill switch is instant. Every use is logged against a known grant.
4. **Apps never send SQL to a shared store.** Row policy is a parameterized predicate the server
   builds. Policies compose by AND. It is tested through the real query path with a second tenant
   as the negative control.
5. **Custom code runs in a real box.** Its own uid and its own VM or container (every worker on
   this Mac runs as the server's user today, so a same-user process is no box). Network egress is
   enforced outside the app: no route to loopback, 169.254.169.254, 100.64.0.0/10 (the tailnet),
   RFC1918 or link-local; DNS is resolved once and pinned against rebinding. Limits on CPU,
   memory, disk, processes and wall time; nothing mounted from the host.
6. **Secrets stay in an outbound proxy.** The credential is injected by the proxy, only for the
   connector's allowed host. Connector verbs carry their own scopes and caps, since an app can
   abuse a connector without holding its key.
7. **Public endpoints are bounded.** Keys expire by default, are stored hashed and carry a fixed
   prefix for secret scanners. Anonymous routes have per-IP and per-app rate limits and a daily
   cost cap that stops the app. Sign-ups go through the disposable-address check Mixpeek uses.
8. **History is out of the writer's reach.** When app B writes app A's table, A's history names B
   and B cannot alter it. A table's owner can revoke any inbound grant on it, whoever granted it.
   Reads of a shared table are logged per artifact with the principal pair, beside the writes.
9. **Supply chain.** Lockfiles with hashes, no install scripts, base images pinned by digest; a
   scan at land and again nightly. Craft builds keep their sha256 check, and an app
   is built and installed only at the commit `tools/registry.json` pins (`be8104a05`), so moving one
   is a reviewed commit. PhotoCraft and AniCraft went in on 2026-12-25 with no diff read.
10. **Kill switch per app.** It stops an app's routes, revokes its tokens and freezes its writes,
    with the reason recorded. It also fires on its own when the cost cap or rate limit trips, and
    it is tested on a schedule from the page and the CLI.

### What amux shows and reads is hostile

- **App content is attacker text wherever amux renders it.** Row values, app names and file
  names in the dashboard, Grid, the CRM or a terminal are escaped everywhere; the dashboard has a
  strict CSP; app HTML is never rendered in the dashboard's origin.
- **One origin per app**, on a registrable domain separate from amux and cloud.amux.io and listed
  in the Public Suffix List, so cookies and storage cannot cross apps. Frames are sandboxed
  without `allow-same-origin`. Uploaded files are served from that sandbox origin with
  `Content-Disposition: attachment` and `nosniff`, under size limits.
- **A worker reading app data is reading untrusted input.** App-sourced content is marked
  untrusted in what a worker sees, and a worker acting on it cannot send, grant, publish or spend
  without the usual owner gate. An app's AI part sees only what the app's grant reaches, its
  tools are the app's grants, and its spend counts against the app's cap.

### Known gap today

Craft apps (`/tools/<id>/`) are served from the dashboard's own origin with no sandbox and no CSP
(found by `add-amux-vw8e`, 2026-12-25), so an upstream app's code can act as the signed-in person.
A grant check on the bridge cannot bind an app that shares the dashboard's origin, so moving Craft
apps to their own origin is the first part of Craft's step 1
(`docs/design/external-tools.md`). Until it lands (`mixpeek-security`): only pinned builds from
the current list load (rule 9), and a new app or a moved pin needs its diff read first; no user-built or
user-chosen Craft app runs on the dashboard origin; and step 1 lands before any user app goes
public. The new origin is a separate registrable domain sharing no cookies with the dashboard,
the shell checks `event.origin`, and the dashboard accepts messages only from the shell's exact
origin with a schema per message type.

### Forks and going public

- **A data fork is a copy, and only narrows.** (A view fork copies the app and stays on the live
  data under the same grants, A20.) It holds only rows the forker could see at fork time
  and carries the source's row policy. Revoking the source's grant does not reach an existing
  fork, so fork is its own verb, off by default on shared tables.
- **Making an app public is an owner decision**, recorded in the ledger. Before an app's first
  public link, and on every land that touches auth, grants, row policy or the box, it passes the
  14-check self-test (the `bad-guy` skill). `mixpeek-security` writes stage 1's exploit and
  negative-control tests outside the implementing lane's context, and reviews at each stage gate.

## Pipelines for users' apps and sites

amux's own path (land gate, CI, builder, deploy-wake, rollback) is the paradigm; users' apps reuse
it rather than getting a second one (A8):

- **An app is a git repo.** A page app or a part-built app keeps its folder under git, local or
  with a remote. A worker's change to it lands through the same gate shape: replay, tests, a
  review, then deploy, then a check that it works live, and a rollback on a red check.
- **Analytics is on by default.** Every app and every public link is wired to `/pub/t` at
  creation, with no step for the user. Its numbers sit beside the app.
- **Connect your own sites.** An outside site joins by a snippet (the PostHog-compatible intake
  works today), a verified domain, and optionally its repo. Once connected, it gets the same
  analytics, the same feature flags and, with its repo, the same pipeline.
- **Production feeds back.** An app's errors, analytics and user feedback become cards for its
  worker, closing the loop the vision describes for amux itself.

## Multiplayer at scale

Today a workspace is one server and one SQLite file on one machine, with each worker in its own
rmux process. That carries
one team and dozens of workers. For hundreds of thousands of agents and people:

- **Identity is global, data is per workspace.** A person has one account across workspaces
  (cloud has Clerk accounts today); a workspace remains the unit of data and policy.
- **Artifacts cross workspaces by grant.** A share from workspace A to a person or app in B is a
  grant on A's artifact, resolved by A's server. No copy is made unless someone forks.
- **Nothing assumes one machine.** Workers run on boxes (local, GKE, AWS already exist), rooms
  can move between server processes, and the store is split so one busy table or log does not hold
  every writer (the database lane, `resume-database-jj3t`, owns this).
- **Every invariant holds at 100x.** The ethos's rule 5 applies to each design above: a grant
  table, a lineage graph and an analytics stream each have to stay queryable at a million
  principals.

## Stages

How each is built, scored and proven, with the lifecycle test: `docs/design/platform-plan.md`.

0. **A record and an identity `authorize` can trust** (`audit-our-dn7b`, 2026-12-25).
   - The ledger verifies again: `/api/ledger/verify` answered `ok=false` at 20:23 on 2026-12-25;
     `resume-database-jj3t` owns the repair, approved by the owner.
   - Retention and moves of audit tables go through the owner: a settings cut that day deleted
     about 1.37M ledger rows (a backup holds them).
   - `AMUX_WORKER_IDENTITY`, `AMUX_CLI_SANDBOX` and `AMUX_CUSTOMER_ISOLATION` move from report to
     enforce, since `authorize` is only as good as the identity it is given.
   - A group member can edit what they are granted; today a member can only watch a shared doc.
1. **Artifact identity and the decision function.** One id scheme over the existing stores; one
   `authorize`, generic over artifact kinds, used by pages, page APIs and the Craft bridge.
   `apps-experience-km89` builds it, tables first (`docs/design/table-artifacts.md` in its
   checkout). A shared table lives in its own file outside `page.db`, because a page's SQL and its
   worker could bypass any policy inside it. Capture starts here: decision records, outcomes and
   turn captures name artifact id and version. Lineage and fork recorded in state
   events. `mixpeek-security` writes the exploit and negative-control tests for `authorize` and
   the tokens before anything is public.
2. **Shared tables.** App parts create table artifacts; a second app, Grid and the CRM mount them
   by grant; row policy enforced in the store; fork-the-view.
3. **Pipelines for apps.** App repos, the gate, deploy, verify and rollback; analytics on by
   default; connect an outside site.
4. **Live Craft.** Craft apps join rooms; GridCraft binds to a table; the xlsx merge fix.
5. **Across workspaces.** Global identity, cross-workspace grants, workers and rooms off a single
   machine.
6. **Learning.** Usage of flexible apps proposes opinionated forks, with lineage to the usage and
   a held-out replay score.

## Lanes working toward this (steered 2026-12-25)

**Superseded 2026-12-26:** `amux-platform` owns every step (`docs/design/platform-plan.md`, "Order and
owner"). The table below is the record of who began what.

| Lane | Working on | Steer |
|---|---|---|
| `apps-experience-km89` | App parts: DB+API, sign-in, files, AI, analytics | Owns the artifact id scheme and the one `authorize` (generic over kinds), tables first; shared tables in their own file; design sent to `mixpeek-security` |
| `implement-full-fefz` | App users and domains | App users are amux identities, so one person carries across apps and workspaces |
| `add-amux-vw8e` | Craft apps | Move Craft apps to their own origin, then open by artifact id through `authorize`, then GridCraft over a table artifact, then rooms |
| `want-find-f53a` | Scheduling and Analytics apps | Shared file and folder links, apps on their own port, connecting an outside site (snippet, verified domain, optional repo); `GET /api/analytics/release?key=&at=&minutes=` gives before, after and week-before numbers for a release's live check |
| `amux-platform` | This doc | Owns the pipeline for users' apps and repos: gate, deploy, live check (on the release query above), rollback |
| `resume-database-jj3t` | The database for 100+ workers | Artifact id, actor and parent on every write; no design that needs one file (isolated: the owner relays) |
| `audit-our-dn7b` | Users, attribution and training audit | Agreed one plan; its review gave stage 0, the opaque id, the (person, worker, app) principal and the capture rules |
| `amux-cloud` | cloud.amux.io accounts and gateway | Global identity and cross-workspace grants are stage 5 |
| `hillclimb-spin-mfa2` | rmux and realtime | Rooms are the live layer for artifacts; they must be able to leave one machine |
| `want-create-eq3r` | Large action traces | Let a trace start from an artifact and walk its lineage |
| `mixpeek-security` | Review | Reviewed the security model (folded in above); writes stage 1's exploit tests |
