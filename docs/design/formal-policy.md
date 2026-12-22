# Formal policy for amux: an audit and an approach

Owner, 2026-11-28: "i'm learning about using lean to define policies for amux and i think a lot
of what we have internally for rules like the board and outbound approval policy could get
benefit from lean/formal verification as well as user level policies and groups etc can you
audit amux for this and come up with an approach".

Vision: A1, A4, A9, A10. Status: proposal. Nothing here is built yet.

## Summary

amux already makes most of its authority decisions in code rather than in prompts (the
outbound rule's own words: "a rule I can talk myself past is not a control"). That is the
precondition for formal verification, and it is mostly met. What is missing is that the rules
are spread over about fifteen modules, each with its own idea of who the caller is and its own
order of checks, and some of the code paths bypass the function that is supposed to decide.

Recommendation, in order:

1. **Consolidate first (no Lean).** Give each policy surface one decision function, and make
   the code unable to skip it. A proof about a function the code routes around proves nothing.
   The board is the clearest case: `db/advance.rs` says every status change goes through it,
   and about 50 lines with `UPDATE issues SET status` in 16 other files do not.
2. **Prove amux's own invariants in a small Lean model**, starting with the pure decision
   function in `crates/amux-core/src/policy.rs`. Keep the Rust code and the Lean model in
   agreement with a differential test that runs on every change.
3. **Use Cedar for user-level policies** (owner, members, groups, workers) rather than inventing
   a policy language. Cedar is AWS's policy language; its semantics are specified and proved in
   Lean, its Rust implementation is differentially tested against that spec, and it ships an
   analyzer that answers "can any worker in this group ever do X" before a policy is saved.
   (Check the current state of `cedar-policy/cedar-spec` before committing to this; my
   knowledge of it is from 2024 to 2026.)

The split matters: amux's built-in rules (an untrusted document never grants authority, no
outbound message leaves without the owner) are fixed and worth proving once. User policies
change every week and are worth analysing each time they change.

## What formal verification can and cannot do here

Lean proves statements about a model. For amux that means: write each decision as a Lean
function, then prove theorems such as "for every policy file and every request, an untrusted
request that tries to add a capability is denied". The theorem covers every input, which a test
suite cannot.

It does not prove that the Rust code does the same thing as the model. Three ways to bind the
two, from cheapest to strongest:

| Binding | How | Fit |
|---|---|---|
| Differential testing | A Rust property test generates random requests and policies, runs the Rust function and the Lean model (compiled as a `lake exe` reading JSON lines) on each, and fails on any disagreement | Cedar's own method; works today for any pure function |
| Runtime monitor | A Lean-checked predicate replays the receipts amux already writes (`_amux_policy_receipts`, the email send log, approval records) and flags any trace that breaks a theorem | Catches a bypass the differential test cannot see, because it checks what happened rather than what a function returns |
| Translation | Aeneas/Charon translate a Rust crate to Lean and the theorems are proved about the translation | Strongest; research-grade tooling; plausible only for `amux-core::policy`, which has no IO |

The plan below uses the first two everywhere and keeps the third as an option for
`amux-core::policy`.

## Audit: where policy lives today

Each row is a place amux decides whether something may happen. "Shape" is how much of it is
already a pure decision; the more pure it is, the cheaper it is to model.

| Surface | Code | Shape | Property worth proving | Fit |
|---|---|---|---|---|
| Capability policy | `amux-core/src/policy.rs` `CapabilityPolicy::decide`, applied by `api/policy.rs` middleware and `authorize_dispatch` | Pure, about 300 lines: built-in guards, then first matching rule, then a default | Untrusted content never expands authority; untrusted external or irreversible actions are never Allow; planners never execute; a cost cap always denies over it | **Best first target** |
| Caller identity | `standing_approvals::is_owner_request`, `human_proof::proven`, `session_verbs::admin_origin`, `email_scope::Caller`, `email::hdr_lane`, `land_approvals::owner_only` | Several predicates for one question, 17 files | No request with a worker origin is the owner; leaving a header off is not owner proof when an owner credential exists | Prerequisite for everything else |
| Board transitions | `db/advance.rs` (the engine), plus gates in `api/board.rs` (20,975 lines): `done_requires_evidence`, `verified_requires_evidence`, `verified_requires_gate_checked`, `verified_requires_peer_actor`, archived immutable, terminal exit needs force, WIP limits, lease | A state machine with guards, partly centralised | `verified` is reachable only with evidence, a checked gate and a peer actor; an archived card never changes; every status write goes through `advance` | High; needs consolidation first |
| Outbound approval | `email_approval.rs` (held email), `outbound.rs` (browser-typed messages and their window), `crm_agent` approve, `runtime_jobs/crm_sender.rs`, bridge posts, `calls.rs`, social publish; surfaced by `approval_cards.rs` | Six paths, each with its own hold record | No external message leaves without an owner decision on its exact bytes; one approval is at most one send; the approver is never the creator; an expired hold never sends | High; a trace property, so it suits the runtime monitor |
| Scopes and environment | `scope_env_layers` (worker, then groups sorted with later winning, then global, with `server.env` over all), `api/scope.rs` write authorization, `AMUX_CAP_` owner-only keys | Pure resolution plus a write check | A worker can only write its own layer; no worker write changes an owner-only key; resolution is deterministic given the layers | Medium |
| Browser profile scope | `browser_scope::profile_allowed` | Pure tiered allow and deny | A deny at a tier always wins at that tier; the most specific allow list replaces broader ones; nothing configured means allow | Medium; small and clean |
| Group messaging | worker sends are shared-group only; `mention_grants.rs` lifts it for one direction, one receiver, until expiry, only from owner input with the UI token | Pure plus a grants file | A worker can never create a grant; a grant never overrides `CC_RECEIVE_DENY` or isolation | Medium |
| Isolation (A9) | isolated workers: no injected prompts, no routing, no worker messages, except three named exceptions; a board only when the owner turns it on, and its notes reach no other worker | Spread across many call sites | An isolated worker receives nothing outside the three exceptions | Medium; a trace property |
| Vault spending | `vault.rs`, `grants.rs` | Pure limits plus single-use allowances | A charge above the limit needs a single-use grant for exactly that (worker, item, amount, merchant); a daily, monthly or yearly limit is never lifted by a grant | High; money |
| Land gate tiers | `land_approvals.rs`, `scripts/review-tiers.txt` | An approval bound to a `git patch-id` | An owner-gated path lands only with an approval of that exact diff | Low; already narrow |
| Worker boundaries | `boundaries.toml` (11 boundaries), `scripts/hooks/boundary-guard.py` | Python pattern rules on tool calls | Out of scope for proof: these match free-text commands, so the useful check is a test corpus, which exists | Low |
| Standing approvals | `standing_approvals.rs` | Keyword overlap, deliberately dumb | Out of scope: this is judgment, and the module's own doc says a wrong match must be explainable rather than impossible | None |

### Findings from the audit

1. **The board's single engine is not single.** `db/advance.rs` states "ALL status-changing
   paths call this. No direct SQL UPDATE on `issues.status` is permitted outside this module."
   On origin/main, about 50 lines with `UPDATE issues SET status` sit in 16 files outside it (some are
   tests; `runtime_jobs/board_drive.rs` alone has 17). Any theorem about the board's state
   machine is only as true as this rule, so it needs a mechanical check: a test that refuses the
   statement outside `advance.rs`, with an allowlist that shrinks to zero.
2. **No capability policy is installed on this machine.** `~/.amux/capability-policy.toml` does
   not exist, so `CapabilityPolicy::default()` applies: `default_effect = Allow`. The built-in
   guards still hold (untrusted content, untrusted side effects, planners), and they are exactly
   the part worth proving, because they hold whatever policy file is installed.
3. **"Who is the caller" is answered in several places.** `is_owner_request`, `owner_only`,
   `hdr_lane`, `email_scope::Caller` and `admin_origin` each answer a version of it. Every policy
   in the table above takes the caller as input, so one `Caller` type, resolved once per request
   from verified facts, is the base of the whole effort. It is also the one that red-team run 7
   already found a hole in ("leaving the header off is not proof").
4. **Outbound has six holds with one rule.** The owner's rule is one sentence ("all direct
   outbound comms ... should go thru the amux approval flow"), and its enforcement is six records
   with six formats. A shared event vocabulary for them (`drafted`, `approved(hash)`,
   `sent(hash)`, `expired`) is what makes the trace theorem expressible, and it would let
   `approval_cards` read one shape instead of five.
5. **Precedence rules are written in prose.** Scope precedence (worker over groups over global,
   `server.env` over all, groups sorted with later winning) and browser scope tiers are described
   carefully in doc comments, and the doc comment is the only specification. These are small,
   pure and easy to get subtly wrong, so they are good early theorems.

## The approach

### Phase 0: consolidate (Rust only, about a week)

- One `Caller` enum resolved once per request (owner with proof, member with scope, worker with
  minted token, app, in-process job, anonymous), carried in request extensions. Every policy
  takes it; no policy reads headers.
- A `board_status_writes` test that fails on `UPDATE issues SET status` outside `db/advance.rs`,
  with today's 16 files on an allowlist that only shrinks.
- One outbound hold event vocabulary, written by all six paths into one table. The existing
  records stay where they are (A10: the hold's own record stays the source); the table records
  the transitions.

None of this needs Lean, and each piece removes a real bug class on its own.

### Phase 1: the capability policy in Lean (about a week)

A Lean 4 project at `formal/` (no Mathlib needed) with a model of `CapabilityPolicy::decide`
and these theorems:

1. `untrusted_never_expands`: for every policy and request, `trust = untrusted` and
   `capability_expansion = true` gives Deny.
2. `untrusted_side_effect_never_allowed`: `trust = untrusted` and an external or irreversible
   action never gives Allow.
3. `planner_never_executes`: a planner role gets Deny for every action other than Read, and
   CapabilityChange outside the planning control plane.
4. `cost_cap_denies`: a matching rule's cost cap below the request's cost gives Deny.
5. `first_match`: the decision equals the first matching rule's effect when no built-in guard
   applies, and the default otherwise.

Theorems 1 to 3 say what no policy file can weaken, which is the claim the code's comments make
("an allow may not weaken it") and nothing checks today.

The binding: a `proptest` in `amux-core` generates policies and requests, writes them as JSON
lines to the Lean executable, and compares effects and rule ids. CI runs it with a few thousand
cases. A disagreement fails the build and prints the smallest case.

A sketch of the model, to show the size (not yet compiled; Lean is not installed on this
machine):

```lean
inductive Effect | allow | ask | deny | rateLimited
inductive Trust | trusted | untrusted

structure Ctx where
  actor : String
  planner : Bool
  action : Action
  resource : String
  trust : Trust
  reversible : Bool
  cost : Nat
  expansion : Bool

def decide (p : Policy) (c : Ctx) : Effect :=
  if c.planner ∧ plannerForbidden c then .deny
  else if c.trust = .untrusted ∧ c.expansion then .deny
  else match p.rules.find? (·.matches c) with
    | some r =>
      if c.trust = .untrusted ∧ (c.action.external ∨ ¬c.reversible) then
        (if r.effect = .deny then .deny else .ask)
      else if r.costCap.any (c.cost > ·) then .deny else r.effect
    | none =>
      if c.trust = .untrusted ∧ (c.action.external ∨ ¬c.reversible) then .ask
      else p.default

theorem untrusted_never_expands (p : Policy) (c : Ctx)
    (h1 : c.trust = .untrusted) (h2 : c.expansion = true) :
    decide p c = .deny := by
  unfold decide; split <;> simp_all
```

### Phase 2: the board state machine (about two weeks, after Phase 0)

Model a card as (status, archived, evidence, gate checked, assignee, lease) and each verb as a
guarded transition. Theorems:

- `verified` is reachable only through a transition whose guard has evidence, a checked gate and
  an actor other than the card's implementer.
- An archived card has no outgoing transition until it is restored.
- A terminal status is left only with `force`.
- Every reachable state satisfies the WIP limit.

The Rust side gains one thing: the transition table in `advance.rs` is generated from, or
checked against, the same table the Lean model reads, so there is one table (A10).

### Phase 3: outbound as a trace property (about two weeks, after Phase 0)

Model a run as a sequence of events over holds. Theorems over every sequence:

- `send(h)` is preceded by `approved(h)` from an owner caller, for the same content hash.
- Each `approved(h)` is followed by at most one `send(h)`.
- No `send(h)` after `expired(h)`.
- The approver of `h` is not its creator.

The binding is the runtime monitor: the Lean checker, compiled, runs as a shell schedule over
the hold event table and the email send log every hour and writes a verdict with `measured` and
`n_considered` (A5). A violation is a WARN and a board card. This also covers the CRM sender
built on 2026-11-27, which sends on the owner's touch approval.

### Phase 4: user-level policies with Cedar (two to three weeks, can start after Phase 0)

Express owner, member, group and worker policies in Cedar:

- principal: a worker, a group, a member or an app (the `Caller` from Phase 0);
- action: the `ActionClass` vocabulary plus amux verbs (send email, open browser profile, write
  scope, approve, spend);
- resource: routes, connector accounts, browser profiles, campaigns, board lanes;
- context: trust, cost, reversibility, time.

Policies live as files (`~/.amux/policies/*.cedar`, and a group's or worker's own file),
resolved at the same three levels as every other scoped setting, so this adds configuration and
no ninth primitive (A1). The `cedar-policy` Rust crate evaluates them inside the existing
`api/policy.rs` middleware.

Two things Cedar gives that amux has no way to do today:

- **Analysis before saving.** When the owner edits a group's policy, the dashboard shows what
  changed in permissions ("workers in `gtm` can now send email to any domain"), computed by
  Cedar's analyzer rather than by reading the text.
- **One language for the scattered allow and deny lists.** `AMUX_BROWSER_PROFILES_ALLOW/DENY`,
  connector scopes, group messaging and email scope become Cedar policies over time, each
  migration keeping the old variable as an input until nothing sets it.

The built-in invariants from Phases 1 to 3 sit above Cedar: a user policy can narrow them and
never widen them, which is the same rule `decide` already states for its built-in guards.

## What not to formalise

- Standing approvals, intake merges and anything else where a model judges similarity. The
  right control there is explainability, and those modules already return their reasons.
- `boundaries.toml` command patterns. They match free text; a corpus of commands with expected
  verdicts is the right check.
- The UI. The predicate the UI shows should be the policy's own function (ethos rule 1: a view
  shares the predicate of the mechanism it describes), which removes the need to prove the two
  agree.

## Costs and risks

- **A model that drifts from the code.** The differential test and the runtime monitor exist to
  catch this. Without them, the proofs are documentation.
- **Toolchain.** Lean 4 via `elan` in CI, about a minute of build without Mathlib. The proofs
  for Phases 1 and 2 are mostly case splits that `simp` and `decide` close.
- **Who maintains it.** A change to `decide` or `advance` would need a matching change in
  `formal/`. The differential test makes that visible on the change rather than months later.
- **Cedar is a dependency on AWS's project.** It is Apache-2.0 and used in production by AWS
  Verified Permissions; the fallback is the same model written in-house, which Phase 1 is
  practice for.

## Where it lives

Owner, 2026-11-30: "Determine where it should live (cicd, policy/rules determination, etc.) for
amux". Two write-ups exist: this one, and the Mixpeek repo's
`research/formal-methods/CONSTRAINT-ENFORCEMENT.md` (2026-11-28), which proposes Dogwood for
agent actions. This section settles placement for both in amux.

The rules answer three different questions at three different times, and each has one home.

| Question | When | Home | Fails how |
|---|---|---|---|
| Is the code allowed to be shaped this way? | Before main (land gate and CI) | `formal/`, `invariants.toml`, Rust guard tests | The change does not land |
| May this request or action happen now? | Request time, in the server | `amux-core::policy`, one `Caller`, policy files under `~/.amux/policies/` | The request is denied or held, with a receipt |
| Did everything that happened obey the rules? | After the fact, on a schedule | A compiled checker run as an amux schedule | A WARN, a failing invariant, a board card |

### Before main: proofs and guards

- **`formal/` at the repo root**, a Lean 4 Lake project beside `crates/`. It holds the models
  and theorems for the built-in rules (Phases 1 to 3) and builds one executable, `amux-policy-ref`,
  that reads JSON lines and prints decisions. It gets its own `CLAUDE.md` and `AGENTS.md` in the
  rule tree. It stays in this repo, not a separate one: the differential test must compare the
  Lean model with the Rust code at the same commit.
- **`invariants.toml` at the repo root, beside `VISION.md`.** It maps each invariant id (A1 to
  A11) to the checks that enforce it: a theorem in `formal/`, a test, a lint, or `procedure:` for
  invariants no rule can decide. It restates nothing (A10); it points. A small script fails when
  an invariant has no entry, so "which invariants are enforced and which are hoped for" has an
  answer.
- **Guard tests that need no Lean stay Rust tests** in `crates/amux-server/tests/`, for
  example `board_status_writes.rs` (Phase 0). They run in `rust.yml` and the land gate like every
  other test.
- **The differential test** lives in `crates/amux-core/tests/policy_differential.rs`. It runs
  when `amux-policy-ref` is built and says it skipped (with `measured: false`) when it is not.
- **CI: a new `formal.yml` workflow**, path-filtered to `formal/**`,
  `crates/amux-core/src/policy.rs`, `crates/amux-server/src/db/advance.rs` and the outbound hold
  modules. It installs Lean with `elan`, builds `formal/`, and runs the differential test.
  It is not part of `gate.yml`, the deploy gate that is kept under a minute. It does not hold
  deploys while it is new. The land gate runs the same job locally when a change touches those
  paths (`scripts/ci-affected.mjs` selects it), so a broken proof still stops the change before
  main. Make it required once it has been green for two weeks.

### Request time: one decision point in the server

- **The decision stays in Rust.** `amux-core::policy` (pure, no IO) decides and
  `api/policy.rs` applies it, with the one `Caller` from Phase 0. Lean is never on the request
  path; it checks the Rust function, it does not replace it.
- **Built-in rules are code, user rules are data.** The built-in invariants (an untrusted
  document never grants authority, nothing external leaves without the owner) are in
  `amux-core` and proved. Owner, group and worker policies are Cedar files:
  `~/.amux/policies/global.cedar`, `groups/<group>.cedar`, `workers/<worker>.cedar`. They resolve
  in the same order as every other scoped setting and are edited from the Scope tab, so they add
  configuration and no new primitive (A1). The Cedar schema that names amux's principals,
  actions and resources is versioned in the repo at `crates/amux-core/policy/amux.cedarschema`.
  A user policy can narrow a built-in rule and never widen it.
- **Policy changes are analysed when they are saved.** Saving a policy file runs Cedar's
  analyzer in the server and shows what changed ("workers in `gtm` can now email any domain")
  before the save takes effect.
- **Agent tool calls move behind the same decision point.** `boundaries.toml` stays the registry
  and the owner's to change. `boundary-guard.py` becomes a thin client that asks the server
  (`POST /api/policy/decide`), because the server holds the history a rule like "a push only
  within 30 minutes of its own gates passing" needs. Those history rules are where Dogwood fits:
  it compiles to Cedar and adds rules over past events. Dogwood calls itself a reference
  interpreter and not production software, so it runs in shadow: replay a week of recorded tool
  calls, compare its verdicts with `boundary-guard`'s, then log-only, and enforcement only when
  the owner decides.

### After the fact: the runtime monitor

- **A compiled checker over the receipts amux already writes** (the outbound hold events, the
  email send log, `_amux_policy_receipts`). It runs as an amux schedule with `kind: shell`, so a
  pass costs no model call.
- **Its verdict is an invariant** in `/api/health/invariants` (for example
  `policy.outbound_trace_holds`) with `measured` and `n_considered` (A5). A violation is a WARN
  line and one card on the amux lane, so it surfaces where problems already surface.

### Not here

- **Not in prompts or `CLAUDE.md`.** A rule a model can talk itself past is the failure this work
  exists to remove. The rule files keep explaining why; the checks enforce.
- **Not in `gate.yml`.** Deploy speed stays under the sub-two-minute target; proofs gate changes
  through the land gate and `formal.yml`.
- **Not a ninth primitive.** Policies are files resolved by scope, decisions are receipts,
  monitoring is a schedule, and violations are board cards.
- **Not judgment.** Standing approvals, intake merges and anything a model decides by
  similarity stay outside, as above.

## Measured against use cases (2026-11-30)

Owner: "come up with a bunch of different use cases for amux and use that to measure/evaluate
the effectiveness of this approach ... then create a global tab for it called policies".

The catalogue is `crates/amux-core/src/policy_cases.rs`: 34 cases, each a story in the owner's
words, a request, and the decision it must get.

- **7 guarantees** hold under every policy. Each runs against the installed policy and four
  hostile ones: allow everything, deny everything, and a rule that hands workers, apps and
  unverified callers the policy, each under both combining modes.
- **27 scenarios** are policies an owner would write. They cover:
  - who: owner, worker, app, unverified caller;
  - every primitive: board, workers, groups, schedules, files, messages, memories,
    environment, outbound, connectors, policy;
  - file paths and exceptions;
  - switching a rule off;
  - rate and cost limits;
  - rule order.

| Measure | Before | After |
|---|---|---|
| Cases the rule model could express | 5 of 34 | 34 of 34 |
| Guarantees that hold under every hostile policy | not checked | 7 of 7 |
| Scenarios decided as the owner meant, strictest rule wins | n/a | 27 of 27 |
| Scenarios decided as the owner meant, first rule wins | n/a | 26 of 27 |

"Before" counts cases whose rules need none of the new features. The original fields
(actions, actors, resource prefixes, trust, reversibility, limits) could not name a group,
a primitive, a kind of caller, a file path or an exception. Every case reports which new feature
it needs (`needs`), so the count is computed rather than written.

What the cases changed in the design:

1. **The policy became the owner's alone, by a built-in rule.** No rule kept a worker from
   rewriting the policy, which matters as soon as the policy can be edited. A deny-everything
   default would also have locked the owner out. Both are now built in
   (`builtin-policy-owner-only`, `builtin-owner-manages-policy`) and two guarantees check them.
2. **A guarantee rules out an outcome rather than naming one.** "A worker acting on text it read
   never sends email without me" was first written as "it asks". Under a deny-everything policy
   it is refused, which is correct (a rule may tighten the boundary, never loosen it). Such
   guarantees now say what must never happen.
3. **The strictest rule wins by default.** Under first-match, a broad allow placed above a narrow
   deny skips the deny. A new policy starts as `deny_overrides`. A file without the field keeps
   first-match, so an installed policy keeps its meaning.
4. **A path rule never claims a request whose path the server cannot read.** That keeps a deny
   from firing on unrelated file calls. An owner who wants "nowhere outside ~/Dev" writes it as
   a deny with an exception, which does cover unknown paths.

The **Policies** tab (global) is where the rules live and are edited: defaults, rules as
sentences, an editor (who, groups, primitives, actions, paths, exceptions, limits), the always-on
rules, "Try a request", the use-case results for the saved policy or an unsaved draft, and recent
refusals. Saving writes `~/.amux/capability-policy.toml` atomically and keeps the previous version
in `~/.amux/policy-history/`.

Not done yet: the Lean model of Phases 1 to 3. The use-case catalogue and its hostile policies are
the executable form of the same theorems over a finite set of inputs; Lean would prove them for
every input.

## Decisions for the owner

1. Start with Phase 0 and Phase 1 now? They are independent of the Cedar decision and small.
2. Cedar for user policies, or an amux-specific policy language proved in-house?
3. Lean in CI: settled in "Where it lives" (2026-11-30). A separate path-filtered `formal.yml`,
   run by the land gate for those paths, not a deploy gate until it has been green two weeks.
4. Dogwood for the fleet's tool-call boundaries: run the shadow replay against `boundary-guard`?
   Boundaries and the guard are the owner's to change.
