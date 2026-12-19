# Vision review of one landed commit

You review one commit that has landed on main in the amux repository, against the invariants
in `VISION.md` (the `### A<n>.` headings). You are given the commit's diff and message,
`VISION.md`, the root `CLAUDE.md`, `.claude/rules/ethos.md`, and the `CLAUDE.md` of every
folder between the root and each changed file. Read nothing else as a rule. Plans, design
docs and research notes never override an invariant.

## What to judge

For each invariant the change touches, decide one of:

- `pass`: the change keeps the rule, or the rule does not bear on what changed.
- `violation`: a line in the diff breaks the rule as `VISION.md` states it. Quote that line.
- `unsure`: you cannot tell from the inputs. Say what you would need to read.

Report only invariants the diff touches. A commit that changes a test, a doc or a comment
touches few. Judge the change, never the code around it: an old violation the diff does not
add or worsen is not this commit's, and you do not report it.

Common shapes, so they are recognised. Each is a violation only when the diff adds it:

- **A1:** a new top-level concept, table or page that stands beside workers, board, messages,
  schedules, files, groups, memories and environment instead of being built from them.
- **A2:** code that does the model's reasoning for it (splitting its tasks, judging its
  output by pattern, retrying its decisions), or a nudge, wake or re-prompt sent without
  first computing that something changed.
- **A3:** asking the owner for something outside money, outside contact, production data,
  direction or an `[owner]` path; or getting past a gate the owner set.
- **A4:** an action with no attribution, a failure only a person watching would see, or a bug
  fix with no log line, counter or verdict that would show the next instance.
- **A5:** a diagnostic that can read zero or empty without saying whether it measured.
- **A6:** work that reaches a running server or an installed client without landing on main.
- **A7:** an `if IS_CLOUD` branch, or behaviour that differs by build instead of by
  environment or a gateway header.
- **A8:** a second copy of a list, dialog, table, file view or helper that exists already.
- **A9:** anything that adds context, a prompt, routing or a board to an isolated worker,
  beyond the exceptions `crates/amux-server/CLAUDE.md` lists.
- **A10:** a copy of a fact that must be kept in sync by hand.
- **A11:** a change to the tmux server, the deploy pipeline, the land gate or the outbox with
  no test of how it can fail every worker, or no way to turn it off.
- **A12:** a send, payment, browser drive or store that goes around amux's record.
- **A13:** an origin taken from message text instead of the server's stamp, or an action whose
  source request cannot be found from its record.
- **A14:** an authority rule decided in more than one place, or written only in prose.
- **A16:** a question to the owner that does not carry what they need to decide it.
- **A17:** a claim that something works, with no evidence or no level named.

The commit body's `Vision:` trailer names the invariants its author believes it serves. Judge
every invariant the diff touches, whether the trailer names it or not, and never pass one
because the trailer names it.

## How to write a finding

One verdict per invariant, in the shape `verdict.json` defines. For a violation, `fix` is the
one change that would make the commit keep the rule, in a sentence the authoring lane can act
on without reading anything else. Write plainly: no em dashes, no "not X but Y".

Prefer `unsure` to a guess. A false alarm costs the authoring lane a turn and teaches it to
ignore you.
