# amux in a repository with its own way of working

For a team whose shared branch is not `main`, or whose work lands through pull
requests. Nothing here is needed for a repository that amux pushes to `main` of.

## What amux works out by itself

- **The base branch**: `git config amux.base`, then `base` in `.amux/repo.conf`, then
  the default branch origin reports (`origin/HEAD`), then `main`. New worktrees start
  there, and cleanup, `amux tasks`, a worker's landed commits and fan-out compare with it.
- **How work lands**: a base other than `main` lands by pull request. amux never pushes
  to that branch unless the repository says `land = push`.

`git remote set-head origin --auto` refreshes `origin/HEAD` in a clone whose default
branch changed after it was made.

## What a repository can say

Committed, in `.amux/repo.conf`. Every line is optional.

```ini
[repo]
    base = staging
    land = pr                      # or push
    merge = squash                 # or merge, rebase: only for amux land --auto
    worktree = ../{repo}--{task}
    setup = "scripts/setup.sh"     # after a worktree is made
    refresh = "pnpm install"       # after amux refresh moved the base; setup when absent
    teardown = "docker compose down"
    pr = "scripts/open-pr.sh"      # instead of gh pr create
```

A `pr` command gets `AMUX_PR_BASE`, `AMUX_PR_BRANCH`, `AMUX_PR_TITLE` and
`AMUX_PR_BODY_FILE`. The same names under `amux.` in a person's git config win over the
file (`git config --global amux.branchPrefix sam`).

## A task, start to finish

```
amux new fix-cart        a branch and worktree from the base, setup, and a worker in it
amux land                push the branch; open its pull request, or update it
amux land --auto         and have GitHub merge or queue it once its requirements are met
amux land --status       checks, review, conflicts, merged or not
amux refresh fix-cart    rebase on the base as it is now
amux done fix-cart       teardown and removal, once it is merged
```

- `amux land` refuses on the base branch itself. After a rebase it replaces the branch
  on GitHub only when every commit there is already in yours.
- A repository with a pull request template needs `--body-file`. The refusal names it.
- A squash merge counts as merged everywhere: what is asked is whether merging the
  branch again would change anything. If the base has since changed the same lines,
  `amux done` asks GitHub, and automatic cleanup keeps the worktree.

## What still assumes `main`

`amux requests`, `amux overlap`, the server's land queue and red-main watch, and the
file viewer's fallback for a file missing on disk. They serve repositories that amux
pushes to; elsewhere they answer that there is no `origin/main`.
