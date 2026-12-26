# Can a team keep working exactly as it does today, with amux on?

Owner, 2026-12-26: "Can these (and anything else) be done in a way where amux is
invisible to the user?" and "define evals that fully runs thru the ... example
and anything else a power user would need."

The team here has one large repo whose shared branch is `staging`, a worktree per
task, its own rules, skills and hooks, and a shell function that starts a task
(`new-task.zsh`). The evals run that function as it is, then compare what amux did
to the agent, the repo and the machine with what was there before.

    python3 evals/power-user/run.py --server <amux-server binary>
    python3 evals/power-user/run.py --server <binary> --only repo

Every run is private: its own home folder, amux home, tmux server, port and git
remote under `/tmp`, removed at the end (`--keep` leaves it). Claude Code and
GitHub are stand-ins (`bin/`), so a run costs nothing and sends nothing. A full run
takes two to four minutes on a busy Mac. `--only` halves can run side by side.

| Group | Asks |
| --- | --- |
| `flow` | Does the team's own script work unchanged, flags and all? |
| `invisible` | Did amux change anything the person owns, or tell the agent anything the repo did not? |
| `repo` | Any base branch; `amux new`, `tasks`, `refresh`, `done`; the repo's own steps; nothing lost |
| `pr` | Does a worker's pull request show on the worker? |
| `leave` | Does uninstall put the machine back? |

## Results

| When | Passed | Not yet |
| --- | --- | --- |
| 2026-12-26, before any change | 6 of 16 | all of `repo`, `pr`, `leave`, five of `invisible` |
| 2026-12-26, with the task commands | 14 of 21 | five of `invisible`, `pr`, `leave` |

What `invisible` found on the first run: amux rewrote the person's Claude settings,
added command files beside them, gave the agent about 4,400 tokens of rules the
repo did not ask for, set 48 extra variables and put its own `tmux` first on `PATH`.

The evals found three faults in the task commands while they were being written: a
folder name that was never filled in, a list that failed when one worktree had no
worker, and a step after an unquoted `;` that was silently dropped (git-config reads
it as a comment; amux now refuses the line).

Review found a fourth: `amux done` looked its worker up by the task's name, so a task
named by its folder kept a worker whose folder was gone, and a worker elsewhere with
the same name could be removed. It now asks which worker is in the folder.

## What it does not show

- The stand-in agent starts and waits. No model runs, so nothing here says how well
  an agent works under amux.
- GitHub's answers are in the shapes `gh --json` documents, not recorded from it.
- One Mac, one terminal server (tmux), one team shape. Codex and Gemini workers and
  many workers at once are not covered.
