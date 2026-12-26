# Orchestration contract

Adopted by the owner on 2026-10-05 ("adopt them all"), after a week of goal spec 12
showed where amux coordinates well and where it does not measure, protect or
offload. The harness enforces these rules through board transitions, git, launch
configuration and the steering queue. Prompts may describe a rule; they never
enforce one. Owner of the harness work: `amux-helper`.

Each rule is a boundary (gets more valuable as models improve) or a scaffold
(compensates for today's models; ships behind a preference and a counter, and is
retired when its counter says it no longer fires usefully).

Design constraint for every change: fewer moving parts and fewer injected
tokens. A rule that adds a mechanism must delete the mechanisms it replaces in
the same phase, and say which.

## Rules

| # | Rule | Kind | Enforced at | Replaces / deletes |
|---|---|---|---|---|
| 1 | A card cannot enter `doing` without frozen acceptance criteria and a typed verification kind (`code`, `deploy`, `proof`, `artifact`); changing them after needs the owner | boundary | board transition | free-text gate lists the worker writes itself |
| 2 | `done` is granted by the server: it measures the commit and runs or observes the check for the card's kind; tests are read-only during the card; a typed `cannot_satisfy` exit replaces worker `force` | boundary | board transition | the evidence text heuristic, duplicate evidence and gate-ack blocks, worker `force` |
| 3 | `verified` needs a reviewer the harness spawns (fresh, read-only, different model where available, not the author); at most three fix rounds, then the owner | boundary + scaffold (cap) | board transition | prose reviewer matching, self-verification |
| 4 | One writer per worktree by default; a failed worktree stops the launch | boundary | launch | the shared-checkout fallback, staged-guard, git-shared-guard, freshness hook |
| 5 | No worker pushes to main; a server queue composes, verifies the composed tree, merges or returns the output | boundary | git + server | client-side `amux land` queue, push-consent, attribution and append-only push guards |
| 6 | Every card carries turn, time and spend budgets and a repeat breaker; exhaustion moves it to `needs-split`. Provider limits, crashes and stalls are told apart | scaffold (numbers) | steering + board | per-producer nudge cooldowns |
| 7 | A card boundary is a fresh session seeded by a harness-built brief; mid-card compaction stays with the provider | scaffold | launch | manual `amux fresh` as the only reset |
| 8 | Closing a card records what was left undone; each item becomes a card or a dismissal with a reason | boundary | board transition | "Structure request" capture cards and their reconcilers |
| 9 | Hub and spoke: peer messages are data, never approvals; no peer delegation; signals are the only clearance channel | boundary | steering | pane peeking as a clearance channel |
| 10 | Bypass flags run only inside a filesystem and network sandbox; credentials stay with the server; each worker gets a minted token instead of a self-asserted header | boundary | launch + API | header-only identity, credentials in worker env |
| 11 | Human gates sit at plan approval and boundary crossings (money, outside parties, production data, credentials), bind to an exact artifact, are single use, and fail closed. Auto-approve never covers scope, money or production data | boundary | board + policy | keyword-matched standing approvals for those categories |
| 12 | Supervision is deterministic first; no model holds kill, merge or push authority | boundary | runtime jobs | (keep) |
| 13 | Injected instructions and memory have byte budgets; a binding rule links the failure that earned it | boundary | scope + memory writer | unbounded composed memory, always-loaded long files |
| 14 | Every rule counts blocks, overrides and correct overrides; a rule that never fires or is always overridden is retired. Providers without status hooks and cost coverage run observe-only | boundary | counters | per-feature env flags nobody reads |

Rule 10's minted token reaches every lane, not only contract lanes (2026-11-09):
each launch of a Claude, Codex, Gemini or isolated worker mints one unless the lane
lists 10 in `AMUX_CONTRACT_RULES_OFF`. Contract lanes are refused without it as
before. Other lanes follow `AMUX_WORKER_IDENTITY`: `report` (default, logs
`worker_identity_would_refuse` and lets the request through), `enforce` (refuses
403) or `off` (the old opt-in behaviour). `GET /api/contract/counters` shows the
counts under `worker_identity`; switch to `enforce` once `would_refuse` stays 0.

Locality is no longer a credential either (2026-11-09, `api/loopback_trust.rs`).
A request from this machine proves itself like any other: the owner bearer, a
member cookie, a lane's minted token, or, on a host behind a sign-in door with no
owner token, the front-door owner secret (`~/.amux/front-door-owner`, which the
door returns to Caddy for the owner and the owner's own CLI reads). What an
uncredentialed local request costs is `AMUX_LOOPBACK_TRUST`: `report` (default,
admitted, counted and named by caller, `loopback_would_be_refused`), `enforce`
(401 `loopback_not_trusted`; `AMUX_RS_NO_LOOPBACK_BYPASS=1` means this) or `off`.
`GET /api/contract/counters` shows it under `loopback`, with
`uncredentialed_callers` naming who still relies on locality.

A connector token is minted for whoever the request proves, not for whoever a
header names or omits (2026-11-09, `api/connector_scope.rs`). A lane's token
holds the bearer to that worker's connectors scope; the owner, a member or an
in-process job (its `org::policy_headers("job:<name>")` mark) prove themselves
as for any other route; a request that proves nobody is anonymous. A worker
header alone still narrows the bearer to that worker's scope, since a name can
only restrict. `AMUX_CONNECTOR_TOKEN_SCOPE`: `report` (default, minted, counted,
`connector_token_would_be_refused`), `enforce` (403 `connector_token_refused`
with how to prove; a lane not yet minted a token is still served and counted) or
`off`. Every mint writes a receipt (`GET /api/policy/receipts`, action
`connector_token_mint`) with actor, on-behalf-of, account, scopes and verdict,
never the bearer. Counts are under `connector_token` in
`GET /api/contract/counters`.

A published app is its own principal with no amux access unless a person gave
it some (2026-11-09, `api/app_identity.rs`). Publishing a port mints an app
credential, returned once and stored only as its hash; the app sends it as
`X-Amux-App-Token` and is attributed `app:<id>` on behalf of its publisher,
held to the calls a person allowed (`api_allow`, `METHOD /api/path` rules; a
worker can only ask, `api_requested`, and approving the link allows exactly
that). It can never be given its own access controls, members, sign-in,
connectors, the vault, grants or scopes. On Linux a loopback call from the
app's process tree without its token is caught by process, including one that
carries the worker token it inherited or the owner token it read from disk.
`AMUX_PUBLISHED_APP_API`: `report` (default, allowed, counted per app and kind,
`published_app_api_would_be_refused`), `enforce` (403 `published_app_api_refused`
with what to do) or `off`. Counts are under `published_app` in
`GET /api/contract/counters`. Still open: a process the app detaches from its
tree, a non-Linux host, or a non-loopback call carrying the owner token is not
caught; governance PRs 16-17 close that.

A held external email is seen and decided only by who may (2026-11-09,
`api/email_scope.rs`). The pending list is scoped to the caller the server
proved: the owner, an owner policy and a Global member see every draft, a
scoped member the drafts of the workers in its scope, a worker only its own,
an app or an unproven caller none. Approve and reject record the proven
identity with `approver_verified: true`, never the name `X-Amux-Approver`
claims; a worker may withdraw only its own draft and never approve; an app can
do neither; a scoped member decides only inside its scope, in every mode but
`off`. Every external send that `AMUX_EMAIL_EXTERNAL_ALLOW` or
`AMUX_EMAIL_EXTERNAL_EXEMPT` lets skip the hold leaves a ledger row and a
policy receipt (`email_external_bypass`) naming the rule and its layer.
`AMUX_EMAIL_APPROVAL_SCOPE`: `report` (default, allowed and counted,
`email_scope_would_refuse`), `enforce` (403 with the next step) or `off`.
Counts are under `email_gate` in `GET /api/contract/counters`.

**The ledger** (`api/ledger.rs`, governance PR 7) is the record every gate
above writes to. A finished command (from `_amux_interactions`) and every
policy receipt land once in `_amux_ledger`, append-only (triggers refuse
UPDATE and DELETE) and hash-chained. The actor is what the server proved
(`owner`, `member:<email>`, `policy:<name>`, `worker:<name>` with its token,
`app:<id>` with its token); a name only asserted goes in `claimed` and the
actor is `anonymous`. Presence, status reports, typing and read markers are
not recorded. `GET /api/ledger?actor=&resource=&kind=&trace_id=&since_h=`
pages it newest first; `GET /api/ledger/verify` walks the chain and names
the first changed or missing row; `/api/audit` reads it as `kind=ledger`.
`AMUX_LEDGER_RETAIN_DAYS` (default 365) prunes a prefix and moves the anchor,
so the rest still verifies; deleting a worker keeps its rows. `AMUX_LEDGER=off`
stops appends. A failed append never fails the request: it logs
`ledger_append_failed`, and verify and `ledger` in `GET
/api/contract/counters` count it.

**Signed checkpoints** (`api/ledger_checkpoint.rs`, governance PR 10). The
chain alone cannot show a rewrite by someone holding the database file: they
can change a row and re-hash every row after it. Every
`AMUX_LEDGER_CHECKPOINT_INTERVAL_S` (default 3600) the `ledger-checkpoint` job
signs the head `(seq, hash)` with this host's Ed25519 key (a 0600 file under
`ledger/`, or the Keychain on a Mac, never the database), stores it append-only
in `_amux_ledger_checkpoints`, and exports it to `ledger-checkpoints.jsonl`,
to S3-compatible storage when `AMUX_LEDGER_CHECKPOINT_S3_ENDPOINT`, `_BUCKET`,
`_ACCESS_KEY_ID` and `_SECRET_ACCESS_KEY` are set (`_LOCK_DAYS` asks for object
lock; `worm` is what the store answered to `?retention`, never assumed), and to
`AMUX_LEDGER_CHECKPOINT_WEBHOOK`. `GET /api/ledger/verify` checks each
checkpoint's signature, link and the hash the chain holds at its seq, the
export file, and the S3 copy of the newest (and that the sink holds nothing
newer). A checkpoint whose seq is lower than the one before it is refused, unless
`_amux_ledger_rejoined` shows the rows it signed were moved by
`scripts/ledger-rejoin.py` and still hash to what it signed (`rejoined` in the
answer). `amux ledger verify --against <file|s3> --pubkey <hex> [--db <copy>]`
does the same for an auditor with only the export and the key. Someone holding
both the database and the key can re-sign a rewrite; only a copy off the host
catches that. `AMUX_LEDGER_CHECKPOINTS=off` stops it; a failed sink is counted
as `ledger_checkpoint_sink_failed` under `ledger_checkpoints` in `GET
/api/contract/counters` and never fails a request.

**One trace per unit of work** (`api/trace.rs`, governance PR 8). A request
without a W3C `traceparent` is an origin and the server mints a trace there;
one with a valid header continues it. Every response names its trace in
`traceparent`. A schedule firing on the cron path mints its own trace and is
recorded in the ledger as its root (`kind=schedule`). Delivering a message to
a worker records a child span on the `cmd_history` row (`trace_id`, `span_id`,
`parent_span_id`, `trace_source`) and writes `<home>/trace/<worker>.current`;
the message text is never changed. The `amux` CLI and the git
`prepare-commit-msg` hook read that file (or `$TRACEPARENT`, or
`$AMUX_TRACE_ID`), so a worker's calls and commits (`Amux-Trace:` trailer)
descend from the last message delivered to it. That is all a worker's
"current" trace means; `trace_source` (`minted`, `inherited`, `delivered`)
says how each record got its trace. Ledger rows, policy receipts and the
sent-email log carry it. `GET /api/trace/{id}` returns the tree, measured, with
the sources it consulted. `AMUX_TRACE=off` turns it off; a failure to write a
worker's file logs `trace_propagation_failed` and is counted under `trace` in
`GET /api/contract/counters`.

**The agent CLI's own telemetry** (`api/cli_telemetry.rs`, governance PR 9).
A Claude lane launches with Claude Code's OpenTelemetry pointed at
`/api/otel` (OTLP/HTTP, JSON); the exporter's headers carry the lane's worker
token through the vault channel, and the rest is configuration on the command
line, isolated lanes included. A lane whose own environment sets OTel is left
alone (`cli_telemetry_user_otel_kept`). `POST /api/otel/v1/logs` accepts only
a worker proving itself with its token. Tool results, rejected tool decisions,
API requests (model, tokens, cost) and turn boundaries land in
`_amux_tool_events` under that worker (`source=otel`, or `hook+otel` when the
status hook saw the same call); prompt and response text and account identity
are never stored, and tool input is redacted and capped. A turn takes the trace
of the delivery that started it when the worker's trace file was written at
most five minutes before the turn's first event, else `unattributed`.
`GET /api/trace/{id}` and `/api/audit` show the rows; `cli_telemetry` in
`GET /api/contract/counters` has `telemetry_received_at` per worker, so a quiet
worker and a CLI that is not reporting differ. Metrics are accepted and
counted, not stored. Codex is not wired (it reads OTel from its config file).
`AMUX_CLI_TELEMETRY=off` stops wiring launches and refuses posts.

Approvals are Needs-you cards (governance PR 12, `api/approval_cards.rs`). A
held external email, a spend grant, a worker's publish request, an owner-gated
land and a capability ask each file one `needsyou` card tagged
`approval:<kind>`, linked in `_amux_approval_cards` by `approval_ref`
(`<kind>:<id>`). The item's own record stays the source of whether it was
approved; the link holds only the card, the decision and the deciding
request's span, and `GET /api/approvals/cards` names the decider from that
span's ledger row. `POST /api/approvals/decide {approval_ref, decision,
reason?, remember?}` runs the item's own approve or reject with the caller's
identity, and every kind's own endpoint closes the card on success. On the
board, `status=done` approves and `status=discarded` rejects; any other move of
an undecided approval card is refused with `code: approval_card`. Workers and
apps never decide, a member never decides their own request, and a scoped
member decides only for workers in scope. "Remember" writes a
`standing_approvals` row (`source = approval:<kind>`) with an exact key: the
same recipients (email), the same merchant up to the approved amount (spend),
the same kind of link (publish). The next identical request needs no card and
its use is logged in `standing_approval_uses` (`door = approval`); these rows
are not matched by keyword or copied into MEMORY.md. Land and capability
approvals cannot be remembered. The needs-input auto-approver decides only
held emails (under its `outbound` switch). `AMUX_APPROVAL_CARDS=off` files no
cards; counters are under `approval_cards` in `GET /api/contract/counters`.

A schedule keeps the creator the server proved (governance PR 13,
`api/schedule_authority.rs`): `schedules.created_by` and `created_by_verified`,
stamped from the ledger's principal resolver. Rows from before it are
backfilled from `schedule_audit.by_who` and stay unverified. Every cron firing
re-checks that the creator still has authority over the target worker: the
owner and policies always do; a member must still sign in and have scope over
it; a worker or app creator must still exist (or be approved); a missing target
worker lapses whoever created it. An unverified legacy creator fires and is
counted. A lapse is recorded in the ledger. `AMUX_SCHEDULE_AUTHORITY=report`
(default) fires and counts `would_skip`; `enforce` pauses the schedule
(`disabled_reason=authority_lapsed`, never deleted) and files one Needs-you card
per schedule; `off` skips the check. `POST /api/schedules/{id}/reown` makes the
caller (a person, scope-checked) its creator and re-enables a paused one.
`POST /api/org/members/{email}/offboard[?dry_run=1]` (owner only) revokes the
member's sign-ins and pending invites, pauses the schedules they created, hands
workers they sponsor (`worker_sponsors`, `PUT /api/workers/{name}/sponsor`) back
to the owner, revokes standing approvals they granted and returns apps they
approved to pending, with one ledger event per item; nothing is deleted.
Counters are under `schedule_authority`.

**Instruction provenance** (governance PR 14, `api/instruction_provenance.rs`):
every `cmd_history` row records `source_kind` (owner, member, worker, schedule,
app, page, chatgpt, email, webhook, web or unknown), `source_ref` and, for
words relayed from outside amux, `relayed_from` (`email:<from> <message-id>`,
`webhook:<platform>:<sender>`). The server derives them from the proven sender
(the ledger principal) and the bridge that relayed the message, never from the
text; a worker name only a header claimed is recorded as `<name> (unproven)`.
A member's send to a non-isolated worker carries the existing server-verified
`[amux-origin: member:<email> ...]` stamp, as a peer worker's send does; the
owner's words carry none, and an isolated worker gets the record as metadata
only. amux records and shows this; it does not score it, and the gates on
money, outsiders and production data apply whatever the source.
`GET /api/workers/{name}/history` (a person: any worker; a worker: its own) and
`GET /api/trace/{id}` show it. `AMUX_INSTRUCTION_PROVENANCE=off` stops it.
Counters are under `instruction_provenance`.

**Agent commit identity** (governance PR 15, `api/agent_commit.rs`): a worker
launches with a bot author and committer, `<worker> (amux)
<worker+<host8>@agents.noreply.amux.io>` (no mailbox; `AMUX_AGENT_COMMIT_DOMAIN`
changes the domain), and `AMUX_HOST_ID`, this server's ledger host id. The commit
hook stamps `Amux-Host` and `On-behalf-of` (`owner` or `member:<email>`: the
delivery's proven sender if a person, else the worker's sponsor, written to
`<home>/trace/<worker>.on-behalf-of`). deploy-wake ignores a commit whose
`Amux-Host` names another server, and says when it matched a commit by worker
name only. `scripts/push-consent.sh` lists another host's same-named lane as
`<lane>@<host8>`. `AMUX_AGENT_COMMIT_IDENTITY=human` keeps the human author; a
worker whose scope sets `GIT_AUTHOR_NAME` keeps it. Counters are under
`agent_commit_identity`.

**Agent CLI sandbox** (governance PR 16, `api/cli_sandbox.rs`): a Claude worker's
launch writes `<home>/sandbox/<worker>.claude-settings.json` from its capabilities:
writes allowed in its own folder, the user's home and temp; another worker's folder
(as `capabilities.rs` draws it, minus `AMUX_CAP_FOLDERS` grants) and amux's secrets
(owner token, `server.env`, connector grants, Gmail tokens, the vault, minted
tokens, other workers' and other groups' env files) denied to the sandboxed shell
and, through `permissions.deny`, to the Read and Edit tools; network `*` unless the
owner sets `AMUX_CAP_NETWORK`; reads of other workers' folders denied only with
`AMUX_CAP_READ_FOLDERS=own`. `AMUX_CLI_SANDBOX=report` (default) writes the layer
disabled and does not pass it; `enforce` passes it with `--settings` and sets
`failIfUnavailable`, so a host without the runtime (Linux: `bwrap` and `socat`)
refuses to run the shell instead of running it unconfined; `off` writes nothing.
`GET /api/workers/{name}/sandbox` shows each rule's source and the measured
runtime; counters are under `cli_sandbox`. Codex lanes report `unsupported`.
Home credential files are denied too (`cli_sandbox::CREDENTIALS`): `.my.cnf`,
`.s3cfg`, `.vault-token`, `~/.config/op`, `~/.password-store`, `.git-credentials`,
the Gemini and Codex sign-ins by default, and `~/.ssh`, `~/.gnupg`, `~/.aws` and
`~/.config/gcloud`, which Claude Code's own sandbox preset already denies (measured
on 2.1.353); `.pgpass`, `.netrc`, `~/.kube/config`, `~/.docker/config.json`, `.npmrc`
and `.pypirc` only when the owner opts in, because lanes use them.
`AMUX_CAP_CREDENTIALS` (worker, group or global, most specific wins) takes names:
`gcloud,ssh` grants (for a preset one that writes `sandbox.filesystem.allowRead`,
so a gcloud lane can be granted instead of broken), `-kube` denies, `*` and `-*`
cover all; the view lists each credential with its decision and an unknown name is
logged, never guessed.

**Turn checkpoints** (`api/turn_checkpoints.rs`): with `AMUX_TURN_CHECKPOINTS=1`
(worker, group or global; off by default) each turn end records the worker's checkout
as `refs/amux/checkpoints/<worker>/<n>` from a temporary index, so its index and HEAD
are untouched; clean and unchanged trees are skipped; `AMUX_TURN_CHECKPOINT_KEEP`
(20) per worker. `GET /api/workers/{name}/checkpoints` lists them (the owner or the
worker); `POST .../checkpoints/{n}/restore` is the owner's (a worker gets 403
`checkpoint_restore_owner_only`) and checkpoints the current state first. Isolated
workers are skipped. Counters are under `turn_checkpoints`.

**Customer boundary** (governance PR 17, `api/customer_isolation.rs`): the owner
marks a group (or a worker, or the whole server) with `AMUX_CAP_ISOLATION=boundary`;
the most specific layer wins, so `none` on a worker opts it out. A boundary worker's
agent CLI launches inside a mount namespace (`bwrap` on Linux, measured at launch;
`docker` with `AMUX_ISOLATION_RUNNER=docker` and `AMUX_ISOLATION_IMAGE`): its folder,
its boundary group's folders and `AMUX_CAP_FOLDERS` grants read-write; the rest of the
user's home and amux's home absent, except hook scripts, `hooks/`, the TLS certificate
(not its key), `bin/`, the worker's rules and sandbox files, `trace/`, `uploads/` and
its own `status-events/`; `~/.claude` with only this worker's project transcripts; a
private `/tmp` per boundary; network shared. The worker reaches the server over
loopback with its own token. `AMUX_CUSTOMER_ISOLATION=report` (default) records the
plan and wraps nothing; `enforce` wraps boundary workers and refuses to start one when
no runner is available; `off` does nothing. Workers outside a boundary are never
touched. `GET /api/workers/{name}/isolation` shows the mounts with their sources and
the measured runner; counters are under `customer_isolation`. A boundary worker cannot
use a git repository rooted above its folders (the home-folder repo), and `uploads/`
and `trace/` are shared across boundaries.

Connector grants are encrypted at rest (governance PR 18). Every grant file is sealed with
AES-256-GCM through `secure_store`; a plain one is sealed on first read and by a pass at boot.
`AMUX_KEY_PROVIDER` picks the key: `file`/`keychain` (the vault master key, a derived key per
purpose), `env` (`AMUX_AT_REST_KEY`, injected by the operator) or `kms` (a stub that refuses).
A grant that does not open is `locked` (mint 503, Gmail health `locked`), never "not
connected". `GET /api/security/at-rest` reports each store measured from the files, including
whether the key sits beside the data; counters are under `at_rest`. `AMUX_ENCRYPT_AT_REST=off`
stops sealing; `amux security decrypt-grants` (owner, sealing off) rewrites grants as plain
files. The database and Claude transcripts are not encrypted by amux:
`docs/ops/encryption-at-rest.md`.

The record for an auditor, a lawyer and an incident (governance PR 19, `api/governance.rs`):
an `auditor` member role reads the ledger, traces, approvals, the at-rest report and the audit
routes and is refused everything else; `GET /api/audit/export` (CSV, OCSF JSON lines, JSON)
marks every row with whether the chain verified it and carries the verdict in its headers;
a legal hold (`/api/audit/holds`, owner) makes matching ledger rows undeletable, so the
retention prune stops at the first one; `GET /api/audit/person` exports what amux keeps about a
person and `POST /api/audit/person/erase` (owner, refused under a hold) replaces their name with
`erased:<id>` while every row keeps its hash, the erasure's own ledger row committing to a
digest of the redacted rows; the kill switch (`/api/audit/kill-switch`, owner) stops every
worker, app and policy publish, email send, connector mint and git push until lifted
(`AMUX_KILL_SWITCH=off` makes it inert). Each use is a `governance` ledger row; counters are
under `governance`. `docs/ops/audit-governance.md`.

Who signs in, and how (governance PR 20, `api/sso.rs`, `api/mfa.rs`, `api/scim.rs`): an OIDC
sign-in (code flow, PKCE S256, single-use state, nonce, signature, issuer, audience, expiry,
`email_verified`) signs in an existing member by email through the same member cookie and
`org_invites` row an invite makes (`via = 'sso'`, 12-hour expiry, `mfa_at` when `amr` names a
factor); a stranger is refused unless their domain is in `AMUX_OIDC_JIT_DOMAINS`, and then
starts with no access. `AMUX_SSO_REQUIRED` (report/enforce/off) sends a member session that did
not come through SSO to `/sso/login`; the owner's own credential is never sent there. TOTP
(`/api/mfa/*`, the page `/mfa`) for members and the owner: secret sealed with the at-rest key,
recovery codes hashed, a code good once. `AMUX_MFA_POLICY` (off/optional/required) says who owes
a factor per session and `AMUX_MFA_ENFORCE` (report/enforce/off) what owing one costs;
`AMUX_MFA_STEP_UP` (report/enforce/off) puts the kill switch, holds, erasure, capability
changes, SCIM tokens and a member's factor reset behind a five-minute `X-Amux-Step-Up` token.
SCIM 2.0 (`/scim/v2/Users`, `/Groups`, a bearer the owner issues, hash kept): a User is a member,
a Group a team; deactivate or delete runs the PR 13 offboarding. Sign-ins, factors, step-ups and
provisioning are `identity` ledger rows; counters are under `sso`, `mfa` and `scim`. The sign-in
door has its own TOTP (`door.py totp <user>`, `DOOR_MFA`). `docs/ops/identity-sso-mfa-scim.md`.

Compliance reads (governance PR 21, `api/compliance.rs`, the shipped `/compliance` skill): `GET
/api/compliance/access-review` (people, workers with their capabilities, apps, SCIM tokens and
standing approvals, each with when the ledger last saw it, plus `findings` that recommend and
never act) and `GET /api/compliance/timeline` (a trace, worker, actor or window merged from the
ledger, the trace tree and trailer-matched commits, with the chain's verify result). Owner,
auditor or admin. `amux compliance evidence` writes a hashed evidence pack from these and the
existing read routes and exits 3 when it is incomplete. Counters are under `compliance`.

Additions from goal spec 12:

| # | Rule | Enforced at |
|---|---|---|
| A1 | Planned production changes (restarts, migrations) run as a server procedure: notice to the owner 30+ minutes ahead, blue/green, a positive control before traffic, automatic hold on failure | server procedure + board |
| A2 | A deterministic runner under the orchestrator dispatches cards, routes idle lanes, starts proof runs when their inputs verify and closes roll-ups; the orchestrator model decides what is in the queue | runtime job |
| A3 | A project's done line (its proof cards) is frozen and measured from day one; scope changes are versioned decisions with the owner's name | board |
| A4 | Stateful systems get a production-scale test bed; restore, replay and scale tests run there before production | environment |
| A5 | Capacity is a scheduling input: provider usage caps, host pressure and the land queue gate dispatch | runner |

## A worker's new worker starts in its groups

Workers message each other only through a shared group, and a worker cannot edit
group membership (`worker_group_membership_refused`). So a worker that creates a
helper puts it in its own groups. Then the helper can report back without the
owner's help (owner, 2026-12-04).

- **Default: inherit.** `POST /api/sessions` from a worker (its `X-Amux-Session`)
  with no `tags`, and `amux register` run inside a worker, give the new worker
  the creator's groups, and record `CC_SPAWNED_BY=<creator>` in its env file. Log verdict: `spawn_groups_inherited`.
- **Never `admin`.** Owner reach is the owner's to hand out. An admin creator
  that wants an admin child names it explicitly.
- **Owner switch:** `AMUX_SPAWN_INHERIT_GROUPS=0` in the Scope tab (worker,
  group or global) turns inheritance off for that creator's new workers, which
  then start in no group unless the request names some. It is read from the
  creator's scope, worker over group over global. Verdict:
  `spawn_groups_inherit_off`.
- **Per create:** `"tags": []`, or `amux register --no-inherit-groups`.
- **Narrower is fine, wider is refused.** A worker may name a subset of its own
  groups. A group it is not in is refused with 403 `worker_group_membership_refused`
  (verdict `spawn_groups_refused`), the same rule the membership PATCH enforces.
  The owner, local members, chats and admin-group workers may name any group.
- Board fan-out (`POST /api/board/launch`) already gave children the
  coordinator's groups. This extends the same rule to every other way a
  worker creates a worker.

## Rule 5 by repository declaration

A repository opts every land into the server queue with one committed key in
`.amux/land.conf`, read from origin/main, so a change cannot weaken its own gate:

```
[amux]
	queueGate = scripts/ci-fast-gate.sh "$AMUX_LAND_BASE" "$AMUX_LAND_TIP"
```

The gate runs on origin/main plus everything ahead of the entry, with the
program the command runs restored to origin/main's bytes. `AMUX_LAND_BASE` is
that main and `AMUX_LAND_TIP` the composed commit. `queueGateTimeout` overrides
the 900 s budget. Red refuses the entry and bisects a batch; a gate that cannot
start or times out refuses without blame, because that is no verdict. Declared
repositories also get the client's `landRegenerate` and `landRegenerable`
handling and `landFastGate` on the server push, and the repository's
`scripts/land_gate.py` owner and receipt legs run per entry.

`amux land` is then the one path, for every lane, and it waits for the outcome.
No declaration means the old path, and every land says so
(`verdict=land_gate_undeclared`). `AMUX_LAND_QUEUE_DECLARED=0` in `server.env`
turns declarations off for the server; `AMUX_LAND_CLIENT=1
AMUX_LAND_CLIENT_REASON=<why>` skips the queue once, logged, which is how a fix
to a broken declaration or a broken server lands.

## A red main after a land

A declaring repository names what green means and what a red gets:

```
[amux]
	queueChecks = rust
	queueChecks = checks
	queueOnRed = revert
```

`queueOnRed` is `fix` (the default), `revert` or `off`; with no `queueChecks`
nothing is watched. `api/land_red.rs` judges each queue push once, oldest
first. A red is attributed only when the push's base was green, no newer main is
green, and the failure survives one re-run of the failed jobs. A flaky,
unmeasured or unattributed red changes nothing and stays with
`scripts/main-ci-watch.sh`. An attributed red from one entry gets a revert
commit, which joins the queue at priority and passes the same gate as any land;
everything else gets a card on each lane (a batch of several entries, a revert
that conflicts or is refused, a revert budget of 2 a day and 1 at a time). A
revert is never reverted, and each repository and sha gets one episode. The
lane is told. `GET /api/land` lists them under `red`. `AMUX_LAND_RED=0` in
`server.env` stops the watch.

## Phases

| Phase | Rules | Exit, measured |
|---|---|---|
| 0, stabilise | consolidation, counters honest | deploy success > 80% over 24 h; open gs12 cards < 200; no orchestrator stall > 30 min |
| 1, make done real | 1, 2, 3, 14 | < 5% of verified cards reopened on audit |
| 2, take mechanical load off the model | 5, A2, 6, 7, 8, 4 | orchestrator messages halve; land wait p95 < 15 min; no lane idle with work available |
| 3, boundaries | A1, 11, 10, 13, 9 | zero unannounced production restarts; zero scope changes without a bound owner approval |

## Acceptance: measured on goal spec 12

The owner, 2026-10-05: "make sure you monitor gs12 work as the acceptance criteria
for these rules". A rule is accepted when GS-12 shows its effect, not when its
code merges. Rollout per rule: a short dogfood on the `amux` lanes, then the
`gs12-platform` group, then the fleet. The hourly GS-12 check (SCHED-543)
reports each measure that applies, with its baseline from 2026-10-05.

| Rule | GS-12 measure | Baseline (10-05) | Target |
|---|---|---|---|
| 1 | gs12 code cards entering `doing` with a frozen contract | not measured | 100% |
| 2 | gs12 `done` granted by a server check; verified cards reopened on audit | 0%; 15% (65 of 438) | 100%; under 5% |
| 3 | gs12 `verified` with a harness reviewer | 0 of 373 | 100% of code cards over the size threshold |
| 4 | shared-checkout incidents in gs12 lanes | gs12 lanes already isolated | 0 |
| 5 | land wait p95; worker pushes to main; batches refused for another lane's change | 45 min; all; 15 min of refusals | under 15 min; 0; 0 |
| 6 | nudges per gs12 lane per day; cards moved to needs-split | about 8 KB/lane/day | down; counted |
| 7 | median compaction generations per gs12 lane | lanes run for days | under 3 |
| 8 | open gs12 cards; closes with a left-undone list | about 675 | under 200; 100% |
| 9 | peer messages with no ask | 82% (09-14 sample) | under 20% |
| 10 | gs12 lanes with credentials in env; bypass lanes outside a sandbox | 20 of 20; 20 of 20 | 0; 0 |
| 11 | scope, money or production-data auto-approvals | 7 deferrals on 10-05 | 0 |
| 12 | kills, merges or pushes decided by a model | 0 | 0 |
| 13 | shared MEMORY.md bytes in ~/Dev/mixpeek; launch bytes per lane | 61,012 B; about 125 KB | under 12,000 B; down |
| 14 | rules with live counters | 0 of 19 | 19 of 19 |
| A1 | unannounced production restarts; bad restores that took traffic | 1; 1 (about 7 h) | 0; 0 |
| A2 | orchestrator queue stalls per day; lanes idle with work available | 81; 2 | under 5; 0 |
| A3 | proof cards verified per day | about 1.4 | rising to finish |
| A4 | MVS restore, replay and crash tests run on the test bed before production | 0 | all |
| A5 | lanes dispatched into a usage cap or host pressure | 7 to 15 lanes, 5 times on 10-04/05 | 0 |

Progress and evidence for each rule live on its card on `amux-helper`'s board,
tagged `contract`. This file changes only when a rule changes.
