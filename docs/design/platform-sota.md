# Platform: the state-of-the-art choice for each gap

Parent: `docs/design/platform.md`. Vision: A18, A19, A20, A21, A22.
The build order, scores and tests are in `docs/design/platform-plan.md`, which also changes two picks
made here: tokens stay server-side until a second machine must check one, and no Zanzibar service or
Cedar is added while `authorize` can express the rules.

Researched 2026-12-26 by amux-platform for the owner. Sources are listed per section; most are
vendor docs, so each choice below names what it bets on.

## The rule behind every pick

amux is Rust, self-hosted first and cloud second, and already runs SQLite and yrs. So each pick
prefers a Rust library we embed over a service we call, and an open standard at the edge over a
format of our own. Two bets carry the whole plan:

1. **One actor per artifact.** Every artifact (a table, a doc, an app, a room) is a small
   single-writer unit with its own SQLite file, addressed by its id and placed on any machine.
   Cloudflare built D1 this way and runs millions of databases; we do the same with our own
   files. This replaces the one 25 GB `amux.db` per workspace.
2. **Apps never touch storage.** Every read and write goes through a named server-side mutation
   or query that carries a token and passes `authorize`. This is how Zero (Rocicorp) and Cloudflare's
   Durable Object Facets work, and it is already security rule 2 in `platform.md`.

## 0. A trustworthy record and identity

| Pick | Why |
|---|---|
| Hash-chained ledger with signed checkpoints published to a separate log (the Certificate Transparency and Sigstore Rekor shape) | `verify ok=false` today means one bad row breaks trust in all of it. Checkpoints bound the damage to one window and let anyone check history without our database |
| Each worker gets its own workload identity (a key held by the server, SPIFFE-shaped), proved on every call | `authorize` can only be as good as the identity it gets. The claimed `on_behalf_of` stays a label |
| Move the three identity switches from report to enforce, one at a time, each behind a counter of what it would have refused | The counters already exist in report mode; enforce when each reads zero false refusals for a week |

## 1. Artifact identity and permissions

| Pick | Why |
|---|---|
| **Zanzibar-style relationship tuples** (`artifact#viewer@person`, `table#parent@app`) in our own store, with SpiceDB's schema language as the model | Sharing, groups, folders and "everything in this app" are relationships. ReBAC answers them, and it extends across workspaces because a tuple can name any global principal |
| **Cedar** (the `cedar-policy` Rust crate) for conditions and hard denies on top of the tuples | Time windows, row predicates, "never public without owner" are rules, and Cedar has `forbid` and a formal analyzer. AWS uses it in Bedrock's agent runtime, and it is now a CNCF project |
| **Biscuit tokens** (the `biscuit-auth` Rust crate) for every app and worker call | Offline attenuation: a worker hands a child a narrower token without calling the server, and the chain is cryptographic. RFC 8693's `act` claim only records who acted. The IETF drafts on agent delegation (Attenuating Agent Tokens; WIMSE Agent Delegation Chain, rev 03, Oct 2026) describe the same model in JWT form; we map to them once one settles |
| **OpenID AuthZEN Authorization API 1.0** (Final since Jan 2026) as the public face of `authorize` | Outside sites and gateways ask amux "may X do Y to Z" over a standard API. Keycloak and AWS Verified Permissions already speak it |
| **OAuth 2.1 plus the MCP authorization spec** at the edge for outside clients | MCP clients (Claude, ChatGPT, VS Code) can then reach artifacts with the same grants |
| Consistency tokens (Zanzibar's "zookies") on every grant change | Stops the "new enemy" bug, where a revoked user still reads content written after the revoke |

## 2. Shared tables and data

| Pick | Why |
|---|---|
| **One SQLite file per table artifact**, single writer, outside any app's `page.db` | Matches the per-tenant pattern Cloudflare and Turso recommend. A page's SQL can never reach it |
| **Server mutators and permissioned queries** (the Zero model): the client calls `addDeal(...)`, and the server runs it after `authorize` with the row predicate built in | No SQL from apps. Read permissions decide which rows sync, so a GridCraft view only ever receives rows its principal may see |
| **Query-based partial sync** to clients, with row versions and 409 on conflict | Local-first speed without last-write-wins data loss (the known weakness of PowerSync and Electric) |
| **Copy-on-write branching for forks**, with the Turso engine (Rust, MVCC, branching is a metadata-only operation) as the candidate store | A fork is a branch that shares pages until it diverges, so forking a million-row table costs nothing. Turso's concurrent writes are still preview; plain SQLite plus our own page store is the fallback |
| Object-store replication per file (Litestream today, segment storage later) | Each artifact backs up and moves on its own |

## 3. Live Craft (GridCraft on a table)

| Pick | Why |
|---|---|
| **A sheet is a table artifact.** xlsx is only import and export | The xlsx merge that fails through yrs 0.28 goes away instead of being fixed. Cells become rows and mutations, so a sheet, an app and an API share one store |
| **Keep yrs for text and Markdown**; trial **Loro** for structured docs (decks, film timelines, sheet layout) | Yrs is mature and already live in `rt_y.rs`. Loro has the movable list and tree that reordering rows, slides and clips needs, and it is the fastest in published benchmarks, but its ecosystem is younger |
| Craft apps join rooms through the same token as everything else | One permission path for files, tables and live sessions |

## 4. Running users' apps safely

| Pick | Why |
|---|---|
| **MCP Apps** (official MCP extension, stable since 2026-01-26) as the embed contract for every app and Craft UI: sandboxed iframe, host-set CSP, JSON-RPC over postMessage | This is the most direct way to make artifacts usable anywhere. The same app runs inside amux, Claude, ChatGPT, VS Code and Copilot without changes |
| **Wasmtime components** for app backends and handlers | Starts in milliseconds, has no filesystem or network unless granted, and is a Rust crate. Fits per-request handlers well |
| **MicroVMs** (Firecracker, or Docker Sandboxes on the Mac) for anything that needs an OS: workers, builds, user code with native deps | A hardware boundary. V8 isolates and Wasm are software boundaries, so they get narrow workloads only |
| **Egress proxy that injects credentials** (the Cloudflare Outbound Workers, Docker Sandboxes and LangSmith Auth Proxy shape) | The sandbox only holds placeholders; the proxy adds the real key per destination host and enforces an allowlist. Fail closed if the proxy is down |
| **A separate registrable domain on the Public Suffix List**, one subdomain per app | Browser-level isolation between apps and from the dashboard. Needs the owner to buy the domain |
| Move the 16 Craft apps onto the same contract and pin their builds | Today they run on the dashboard origin with no sandbox, CSP or pins |

## 5. Pipelines for users' apps

| Pick | Why |
|---|---|
| amux serves each app as a **git remote** (smart HTTP), so `git push amux` from a local repo is the deploy | Local git keeps working; nothing new to learn |
| The **land gate generalized**: build, the app's tests, a review, the 14-check bad-guy test before the first public link | The same pipeline amux uses for itself |
| **Immutable versions, deploy by moving a pointer**, a preview URL per commit | Rollback is instant and exact |
| **Progressive rollout with guardrail metrics** from our own analytics: compare exposed and unexposed users, advance stages only while guardrails hold | The Datadog and Spotify Confidence pattern. Auto-rollback only on metrics where "worse" is unambiguous (errors, latency, crashes), with stricter thresholds than for a human review |
| Analytics on by default for every app, and one snippet to connect an outside site | `GET /api/analytics/release` becomes the live check |

## 6. Scale to a million participants

| Pick | Why |
|---|---|
| **Control plane separate from data plane**: a small directory maps artifact id to the machine holding it, and stays off the hot path | Cloudflare's lesson from D1 at millions of databases. No request waits on a global database |
| **Artifacts and rooms placed by id** across machines, moved when hot | One actor holds roughly hundreds to a thousand simple writes a second; scale comes from many actors |
| **A workspace is a namespace**, not a server | Cross-workspace grants are tuples naming global principals |
| Workers in microVMs scheduled across hosts, talking to artifacts only through tokens | Removes the one-machine, one-terminal-server limit |

## 7. Attribution and lineage

| Pick | Why |
|---|---|
| A lineage graph shaped like **W3C PROV** (entity = artifact version, activity = turn or mutation, agent = principal) | It answers "who made this and from what" in one query, and it is the standard vocabulary auditors know |
| **C2PA Content Credentials** (spec 2.4, with the AI Disclosure assertion) on media leaving amux: FilmCraft, PhotoCraft, decks | Provenance travels with the file outside amux. Credentials are stripped by re-encoding, so the internal graph stays the source of truth |

## 8. Learning as people use it

| Pick | Why |
|---|---|
| **GEPA-style reflective optimization** (ICLR 2026 oral; DSPy adapter) over traces, aimed at app configs, worker skills and prompts | It reads trajectories in plain language, proposes targeted edits and keeps a Pareto set. No weight training needed |
| A validation set to optimize on and a **held-out replay** set to accept on | The Fireworks Eval Protocol shape. A change ships only when it wins on data it never saw |
| A proposed change is an **app fork with lineage** to the usage that produced it, and goes through the pipeline in section 5 | Learning uses the same fork, permission and rollout machinery; the person decides whether to adopt it |

## Order

Stage 0 and 1 as in `platform.md`, with Biscuit, tuples and Cedar as the concrete parts of
`authorize`. Then shared tables (2) and the app pipeline (5) in parallel, MCP Apps and sandboxing (4)
before anything goes public, Live Craft (3), scale (6), and learning (8) last because it needs the
others' traces.

## Sources

- Authorization: [Auth0, ReBAC vs ABAC](https://auth0.com/blog/rebac-abac-openfga-cedar/), [Cedar paper](https://arxiv.org/pdf/2403.04651), [AuthZed on AI authorization](https://authzed.com/blog/policy-engines-dont-work-for-ai-authorization-heres-why), [AuthZEN 1.0 Final](https://openid.net/authorization-api-1-0-final-specification-approved/), [Keycloak AuthZEN](https://www.keycloak.org/2026/05/authzen-as-experimental-feature)
- Tokens: [Attenuating Agent Tokens draft](https://www.ietf.org/archive/id/draft-niyikiza-oauth-attenuating-agent-tokens-01.html), [WIMSE Agent Delegation Chain draft](https://www.ietf.org/archive/id/draft-asor-wimse-agent-delegation-chain-03.html)
- Sync: [Zero 1.0](https://infoq.com/news/2026/06/zero-version-1), [Zero docs](https://zero.rocicorp.dev/docs/when-to-use), [Choosing a sync engine in 2026](https://johnny-sh.pages.dev/blog/choosing-a-sync-engine-in-2026)
- Storage: [How D1 scales to millions of databases](https://blog.cloudflare.com/d1-control-plane/), [SQLite in Durable Objects](https://blog.cloudflare.com/sqlite-in-durable-objects), [Durable Object Facets](https://blog.cloudflare.com/durable-object-facets-dynamic-workers), [Turso concurrent writes](https://turso.tech/blog/concurrent-writes-on-turso-cloud)
- CRDTs: [Loro docs](https://loro.dev/docs), [Yjs vs Automerge vs Loro 2026](https://www.pistack.xyz/posts/2026-12-08-crdt-engines-yjs-vs-automerge-vs-loro/)
- Sandboxing: [AI code sandboxes study](https://arxiv.org/html/2606.08433), [Firecracker vs gVisor](https://fly.io/learn/firecracker-vs-gvisor/), [Cloudflare sandbox outbound auth](https://developers.cloudflare.com/changelog/post/2026-04-13-sandbox-outbound-workers-tls-auth/), [Docker Sandboxes credentials](https://docs.docker.com/ai/sandboxes/configuration/credentials/), [LangSmith auth proxy](https://langchain.com/blog/how-auth-proxy-secures-network-access-for-langsmith-agent-sandboxes)
- Embedding: [MCP Apps](https://blog.modelcontextprotocol.io/posts/2026-01-26-mcp-apps/), [MCP Apps spec](https://modelcontextprotocol.io/seps/1865-mcp-apps-interactive-user-interfaces-for-mcp)
- Delivery: [Datadog guardrail metrics](https://www.datadoghq.com/blog/guardrail-metrics/), [Spotify Confidence auto-rollback](https://confidence.spotify.com/glossary/auto-rollback.md)
- Learning: [GEPA paper](https://arxiv.org/abs/2507.19457), [Fireworks self-improving agents](https://fireworks.ai/blog/self-improving-agents-eval-protocol)
- Provenance: [C2PA synthetic content guidance](https://c2pa.org/wp-content/uploads/sites/33/2026/07/Use-of-Content-Credentials-to-Identify-Synthetic-and-Non-Synthetic-Content.pdf), [State of content authenticity 2026](https://contentauthenticity.org/blog/the-state-of-content-authenticity-in-2026)
