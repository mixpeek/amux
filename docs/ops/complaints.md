# Complaints: what slowed a task down

Owner, 2026-12-24 (MSG-165934), after leodev's "let your agents complain":

> When you finish a task, complain about it. Tell me what slowed you down: flaky
> tests, broken scripts, stale docs. You get two complaints, so pick the worst.
> File each one as an issue. Say what happened, how to reproduce it and what it
> cost you. Don't fix it now. Every night, group the complaints and open PRs.
> Anything risky waits for me.

## Filing (every worker)

When `amux board done` closes a card, it prints one line asking for that task's
complaints. Answer it, or skip it when nothing slowed you down:

```bash
amux complain --card AF-123 \
  --what "e2e/foo.spec.ts failed twice on a port another run held" \
  --repro "run two e2e specs at offset 0 at once" \
  --cost "25 minutes and one wrong diagnosis"
```

Or `--stdin` with `What:`, `Repro:` and `Cost:` lines. All three are required.
A task gets two complaints; a third for the same card is refused, so pick the
worst. Do not fix it in the same task.

Each complaint is one JSON file in `~/.amux/complaints/<YYYY-MM-DD>/`, named by
its id (`CMP-...`). Filing one starts no model turn. `amux complain ls` lists
them. `AMUX_COMPLAIN_PROMPT=0` at a scope silences the prompt;
`AMUX_COMPLAINTS_TO` names the lane that receives them (default
`amux-frustrations`).

Mixpeek's monorepo routes its own complaints to `mixpeek-frustrations` under its
root CLAUDE.md (that lane owns that half).

## The nightly run (the receiving lane)

A gated schedule on the receiving lane fires at 02:30 only when
`scripts/complaints-pending.sh` finds open complaints addressed to it. The run:

1. `amux complain ls --days 2` and read every open one addressed to this lane.
2. Group them by cause, not by wording: two complaints about one flaky spec are
   one group.
3. For each group, file one card on this lane's own board naming the complaint
   ids, the workers and the summed cost. A group that matches an existing card
   or `frustrations.md` entry goes on that card instead.
4. Fix each group whose fix is safe: on `main` (this repo has no PR branches),
   with a test and a log signal (A4). The commit cites the complaint ids.
5. A fix inside the owner boundary (money, outside people, customer data, an
   irreversible change beyond this lane, another worker's stop) is not made: the
   card goes to `needsyou` with the question in one sentence.
6. `amux complain mark <ids> --card <ID> --status grouped|fixed|declined`, so the
   next night does not reread them.
