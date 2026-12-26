# A board that tells the truth, or stays off

Owner, 2026-12-25 (MSG-167166): research how the best projects make sure tasks are
created automatically and linked to messages and commits, and how status mirrors what
the worker is doing. The board must stay optional. The card page is overwhelming.

## What was wrong here (measured 2026-12-25)

| finding | number |
|---|---|
| Commits linked to a card in 14 days | 980 |
| of those, linked by a guess ("the worker's only open card") | 970 |
| guesses confirmed by the commit's own `Amux-Request` trailer | 45 |
| guesses whose trailer names a different message | 528 |
| guesses that cite no message, so nobody can check them | 397 |
| Open captured cards whose request had already landed on main | 22 |
| of those, visible to the job that closes them | 0 |
| Active workers shown as working on a card | 0 of 31 |

AF-1918 showed all of it. Its one real commit was live on Dec 23. The card still read In
Progress, listed 594 files from the worker's other commits, and was 58,500 px tall with
637 controls.

Two causes:

1. **A guess was stored as a fact.** `commit-report` gave any commit that named no card to
   the worker's only open card.
2. **The closer could not see main.** `capture_reconcile` scanned `git log` at the shared
   checkout's HEAD. Workers land from their own worktrees, so that checkout was 674
   commits behind.

Of the 31 active workers, 22 have no board on purpose, 5 were answering a question and 3
were working with no card.

## What the best projects do

Read from their docs, source or issue trackers on 2026-12-25.

**Links**

- **Linear** has three link strengths. `fixes` moves the issue, `part of` links without
  closing, `relates to` never moves status. A link its AI guessed gets the weak kind, so a
  guess cannot close anything. A `skip` word stops a removed link from coming back.
  ([GitHub](https://linear.app/docs/github), [reviews](https://linear.app/docs/reviews))
- **Devin** and **Cursor** tie one chat thread to one session, so a follow-up joins the
  current work unless the person asks for a new one. ([Devin](https://docs.devin.ai/integrations/slack))
- **GitHub Copilot** links every agent commit to the session log that produced it.
  ([docs](https://docs.github.com/en/copilot/how-tos/copilot-on-github/use-copilot-agents/manage-and-track-agents))
- No product we read links each chat message to a task. amux already does.

**Status**

- **Agent Orchestrator** never stores status. It computes it on read from the process, the
  hooks and the pull request. ([source](https://github.com/OrchestratorInc/agent-orchestrator/blob/main/backend/pkg/contract/status.go))
- **Linear** keeps two facts apart: the agent's run state (automatic, goes `stale` after 30
  quiet minutes) and the issue's state. ([docs](https://linear.app/developers/agent-interaction))
- **GitHub** moves an issue forward only, with one named exception, so automation does not
  fight a person. ([docs](https://docs.github.com/en/issues/tracking-your-work-with-issues/learning-about-issues/about-issue-statuses))
- **What fails:** asking the agent to report its status. Claude Code's own docs say
  teammates sometimes forget to mark a task complete, and its task tools are off by default
  on newer models. ([teams](https://code.claude.com/docs/en/agent-teams), [tools](https://code.claude.com/docs/en/tools-reference))
- **Also fails:** reading one hook as one state. In one day, 74 of 75 "needs input" alerts
  arrived as a command was starting. ([issue](https://github.com/OrchestratorInc/agent-orchestrator/issues/6224))

**Optional board**

- None of the products we read documents a switch per worker, project and whole install.
- GitHub hides issues when a repo turns them off and brings them back unchanged. Its status
  sync moves nothing at switch-on; each item syncs at its next change.
  ([docs](https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/enabling-features-for-your-repository/disabling-issues))

**Chat that is no task**

- **Backlog.md** has the clearest rule: skip pure questions, read-only looking around and
  trivial edits. ([guide](https://github.com/MrLesk/Backlog.md/blob/main/src/guidelines/cli-instructions/overview.md))

## The rules for amux

1. **The message is the record. The card is a view of it.** Messages, commits and sessions
   are recorded whether or not a board exists. `GET /api/requests/MSG-n` already answers
   for a message with no card.
2. **A link names its proof.** Commit to message by the `Amux-Request` trailer, message to
   card by `cmd_history.card_id`. Without either, the commit stays unlinked.
3. **Status comes from facts:** landed, live, closed, waiting on the owner, working. The
   worker is never asked.
4. **Only proof closes a card.** A worker who reopens it wins.
5. **Off means off.** No card is written, nothing about the board enters the prompt, no gate
   applies. Turning it on again brings the old cards back and moves nothing in bulk.
6. **The card opens on one screen:** where it stands and why, what it produced, the words
   that asked for it when the title does not say them. Everything else is one click away.

## Built

- `commit-report` follows the trailer to the message's card and never guesses.
- The closer reads `origin/main` as well as the checkout. It runs every minute, and
  rescans commits only when main has moved.
- A worker that is mid-turn on the owner's newest message claims that message's card, so
  the card moves to In Progress without the worker being asked. Epics and cards in triage
  are left alone.
- A card split out of a larger request shows its epic's request, and says so.
- The claimer and the closer skip a worker whose board is off.
- The card page follows rule 6. Links stored by the old guess stay in the database and are
  left out of the page.

**Decision:** the dependency, epic and date housekeeping keeps running when a board is off.
It moves only cards somebody wired together on purpose, and coordinators rely on it.

## Next

1. The post-commit reminder has no board check, so a worker with its board off can still
   see it.
2. **A weak link** for a commit that cites nothing: "made while working on MSG-n". It shows
   on the page and can never close a card.
