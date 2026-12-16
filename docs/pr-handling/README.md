# Pull request handling for mixpeek/amux

The owner asked on 2026-10-26 for a scheduler that looks at the repo's open pull
requests and handles them, and is allowed to merge. On 2026-10-27 he asked
for it to be a closed loop: the handler posts its own reviews, so a PR
moves without him.

## How it runs

- **Watcher** (`shell` schedule, every 15 minutes): `scripts/pr-watch.sh`.
  It reads the open PRs (head commit, plus comments and reviews by anyone
  but the handler's own login) and any fork CI runs waiting for approval.
  It also reads whether each PR's CI is still to finish, green or red.
  When that set changes, it runs the handler. So a contributor's push or
  reply wakes it, and so does a CI run finishing. Its own review and a CI
  run starting do not. A quiet tick costs no model turn. Each run
  prints a `verdict=` line (`woke`, `unchanged`, `no_prs`, `unmeasured`,
  `wake_refused`), which shows in the schedule's run history.
- **Handler** (`tmux` schedule on amux-frustrations, run only by the
  watcher): the prompt below. It reviews each PR, then merges it, closes it
  or leaves it open with a reason.
- **Log**: the handler appends one block per run to
  `docs/pr-handling/<YYYY-MM>.md` and commits it.

Test: `scripts/test-pr-watch.sh` (in `checks`).

## Handler prompt

Handle the open pull requests on mixpeek/amux. The watcher woke you because
the set changed. Owner authority (owner, 2026-10-26 and 2026-10-27): you
may merge, and you post your own reviews (closed loop).

1. List them: `gh pr list -R mixpeek/amux --state open`. Read with the App
   token (`eval "$(~/.amux/github-app/get-token.sh)"`, then confirm a limit
   above 5000 with `gh api rate_limit`). Merge and approve as the admin
   identity: `env -u GH_TOKEN -u GITHUB_TOKEN gh ...` (owner-gh). The App
   token cannot.
   Recipe and pitfalls: memory `upstream-pr-landing-recipe`.
2. Skip an outside contributor's PR whose head commit and comments are
   unchanged since your last verdict in the log: it is waiting on them. Never
   skip your own sandbox PR that is still blocked (step 4). For the
   rest, read the diff (`gh pr diff N`) before deciding anything.
   - A fork's CI waits in `action_required`. Approve the run
     (`gh api -X POST repos/mixpeek/amux/actions/runs/<id>/approve`) only
     after reading the diff, including `package.json`, workflows and scripts,
     because `checks` runs the fork's tree.
   - Verify it: fetch `pull/N/head`, cherry-pick it onto `origin/main` in a
     detached worktree, and run the tests it touches. When it adds a guard,
     mutate the guard out with `scripts/mutate.sh run` and require a test to
     fail. If main's `rust` is red, compare with main before blaming the PR.
3. Decide, and record what you read:
   - **Merge** when `checks` is green on the PR, your own run passes and you
     can say what its tests would catch. Use `--squash` when the commits are
     authored by a model, otherwise `--rebase`. Never add a Claude
     co-author. Then confirm the commit is on `origin/main` and check its
     author line.
   - **Close** only as a duplicate, superseded or obsolete, and name the
     commit or PR that replaces it.
   - **Leave open** with one line saying what it waits on and who owns that.
     A product decision, a paid feature or removal of a user-facing feature
     is the owner's: list the options and leave it.
   - A PR touching a fleet-wide path (the `amux` CLI, `runtime_jobs`, the
     launch path, `spawn_periodic`) needs your full suite run before merge.
4. **Your own sandbox PRs** (opened by owner-gh from a
   `contrib/amux-sandbox-*` branch through `/amux-contribute`): nobody reads
   their comments, so a comment leaves them open forever (2026-10-28: #395,
   #396 and #397 sat 13 hours on blockers of a few lines each). Fix the
   blocker yourself, keeping the author line and dropping any Claude
   trailer:
   - Rebase onto main and resolve conflicts.
   - Fix the failing test or fixture, or add the missing registry row.
   - Drop an unrelated hunk that breaks CI.

   Then push the fixed commit to the PR's own branch (`git push
   --force-with-lease`), so GitHub CI runs it instead of this Mac. The
   watcher wakes you when CI finishes, and you merge it green. Say in the
   log what you changed. A blocker that needs a design decision is the owner's:
   list it in your final message.
5. Tell an outside contributor, as the admin identity: `gh pr review N
   --request-changes --body-file F` for a blocker, `gh pr comment N` for a
   question, and a short thank-you comment on a merge or a close. Name the
   file and line, say what breaks, and offer a way to fix it. Read the PR's
   comments first and post at most one review per head commit. Run the
   anti-slop pass on the text. Put the posted URL in the log.
6. Append a block to `docs/pr-handling/<YYYY-MM>.md` with one line per PR:
   number, verdict, the evidence (commands and results), and any draft.
   Commit it with `Amux-Request: MSG-97357`, then land it on
   main with fetch, rebase and push.
