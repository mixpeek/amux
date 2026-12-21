# SpannerCG evaluation: does a code graph cut our agents' tokens?

Owner ask (Chat, 2026-12-20 19:55 and 20:01): "Should we integrate SpannerCG
into amux" / "Have it evaluate and measure first on proper use cases then
iterate if it works well then integrate and roll out."

**Verdict: no. Do not integrate it.** On six real tasks across amux and
mixpeek, SpannerCG did not reduce tokens. The answers were as correct or
less complete than without it, and runs took longer. The integration and
rollout steps were not started, as the order required.

## What SpannerCG is

Google's open-source code-graph indexer (npm `@google-cloud/spannercg`,
v0.1.19 tested). It parses a repo into symbols and relationships, stores the
graph in Cloud Spanner or local Spanner Omni, and serves it to coding agents
through an MCP tool, `spannercg_explore`, which returns a symbol's source plus
its callers and callees. Google claims up to 50% fewer tokens and 65% fewer
tool calls.

## Setup (local only, no Cloud Spanner, nothing billed)

- Spanner Omni `2026.r4-lts.1` (arm64 image) in a private colima VM
  (`amux-scg`: 4 CPUs, 12 GB RAM, 20 GB sparse disk), `--network host`.
  Port 15000 reached the Mac through colima's forwarder.
- CLI installed in a scratch directory, not globally. `spannercg setup
  --backend omni` was run with no input so it could not add itself to any
  agent's MCP config; `~/.claude.json` had no MCP servers before or after.
- Both repos indexed from detached worktrees at origin/main (amux
  `ee3561b19`, mixpeek `0f3c14a9b33`), heuristic extraction (no SCIP).

| repo | files | symbols | relationships | wall | peak RSS |
|---|---|---|---|---|---|
| amux | 1,922 | 57,198 | 263,168 | 32 s | 2.8 GB |
| mixpeek | 37,237 | 631,468 | 1,930,483 | 311 s | 8.7 GB |

The whole Omni VM took 1.1 GB on disk. Setup friction was low on Linux and
moderate on this Mac: Omni needs Docker with host networking, and colima's
start switched the machine-wide docker context (put back by hand).

## Method

Six read-only questions, each with an answer checkable against the code or a
recent commit, chosen to cover the cases Google says the graph helps most:

| id | repo | kind | question | ground truth |
|---|---|---|---|---|
| A1 | amux | where is it wired | how the worker-description refresh job starts, ticks, decides and reports | `lib.rs` spawn, `runtime_jobs/desc_refresh.rs` tick, 10 named facts |
| A2 | amux | cross-file trace | what keeps the Chat tab's scroll and the composer caret across re-renders | commit `ee3561b19`, 7 named facts |
| A3 | amux | refactor, many callers | every production call of `api::mdai::resolve_model` (a same-named function exists) | 14 sites in 11 files (git grep) |
| M1 | mixpeek | cross-file trace | where BYO vectors in a named collection are recorded as its indexes | commit `fbb375b2809`, 5 named facts |
| M2 | mixpeek | where is it wired | the function writing a Gemini spend meter row, and its callers | `_meter_gemini_generation` and its 2 call sites |
| M3 | mixpeek | refactor, many callers | every production call of `assert_not_frozen` | 9 sites in 8 files (git grep) |

Each ran as a headless Claude Code session (`claude -p`, model
`claude-sonnet-5-5`, stream-json output) in the repo's worktree, with Read,
Grep and Glob allowed and Bash, Edit, Write and subagents denied. Three arms:

- **off**: no MCP server (`--strict-mcp-config` with an empty config).
- **on**: the SpannerCG MCP server configured, nothing else said.
- **hint**: as on, plus one appended system-prompt line telling the agent to
  call `spannercg_explore` first for structure and caller questions (what the
  official plugin's skill does).

Two runs per task for off and on, one for hint: 30 runs, the cap. Input
tokens count fresh, cache-write and cache-read tokens together. Answers were
graded by the named facts above. Harness and raw stream-json output:
`~/.amux/tmp/amux/scg/` (`run.sh`, `analyze.py`, `runs/`, `answers/`).

## Results

Mean per task (input tokens, tool calls, wall seconds; correct = facts found):

| task | off tokens | on tokens | hint tokens | off / on / hint tool calls | off / on / hint wall s | correct off / on / hint |
|---|---|---|---|---|---|---|
| A1 | 199,538 | 245,719 | 204,719 | 3 / 4 / 4 | 24 / 32 / 18 | 10/10, 10/10, 10/10 |
| A2 | 487,934 | 311,928 | 588,128 | 10 / 6 / 10 | 30 / 22 / 28 | 7/7, 7/7, 7/7 |
| A3 | 385,230 | 202,790 | 442,760 | 8 / 2.5 / 11 | 24 / 17 / 27 | all 14 sites in every run |
| M1 | 274,279 | 509,759 | 441,149 | 7 / 10 / 9 | 18 / 40 / 31 | 5/5, 5/5, 5/5 |
| M2 | 662,716 (n=1) | 804,283 | 475,816 | 11 / 16.5 / 9 | 33 / 52 / 36 | 5/6, 2/6, 5/6 |
| M3 | 201,933 | 164,678 | 207,117 | 2 / 1.5 / 3 | 18 / 16 / 17 | 9/9, 9/9, 9/9 |

Totals and ratios:

- Summed over all runs, on used 19% more input tokens than off (4.48M over 12
  runs against 3.76M over 11), 17% more output tokens, 14% more tool calls,
  and 39% more wall time.
- Geometric mean of the per-task on/off token ratio: 0.96 (4% fewer). The
  hint/off ratio: 1.09 (9% more).
- **The "on" savings came from runs that never called SpannerCG.** With the
  server configured but not mentioned, the agent called `spannercg_explore` in
  4 of 12 runs (the tool is deferred and has to be found through tool
  search first). The A2 and A3 savings came from runs with zero SpannerCG
  calls, so they are run-to-run variance and not the graph.
- Runs that did call it, against the same task's off mean: A1-on-1 +45%,
  M1-on-1 +75%, M1-on-2 +97%, M2-on-2 +19%, A2-hint +21%, M1-hint +61%,
  M2-hint -28%. Six of seven used more tokens.
- Each `spannercg_explore` result averaged 23,200 characters (max 26,000),
  against 3,100 for the average Grep or Read result. One explore call costs
  about seven ordinary tool results, and the agent still read the files it
  pointed to.
- Correctness was equal except M2, where both on runs named the lower-level
  row writer (`log_inference_usage`) and missed the Gemini wrapper's call
  sites, including the OCR fallback the question was about.

Noise and limits: two runs per arm is small, and the first run of each task
pays the prompt-cache write (visible in the cost column of the raw data), so
compare tokens, not dollars. M2's first off run was lost to a harness edit
made while it ran, so M2 off is one run. Indexing used heuristic extraction;
SCIP artifacts would make the graph compiler-exact but would not change the
size of what the tool returns.

## Why it did not help here

1. Grep and Read are already cheap on these repos. The agent found each
   answer in 2 to 12 tool calls without the graph.
2. Every session carries about 200k tokens of standing context (the global
   and repo CLAUDE.md files) whatever tool it uses, so per-question savings
   are a small share of the total.
3. The explore tool returns whole sources with their neighbours, about 6k
   tokens a call, so one call spent more than the greps it replaced.

## Recommendation

Do not integrate or roll out SpannerCG. Step 3 (iterate on stale-index
refresh and setup) was skipped because the measurement did not clear the bar
(about 25% fewer tokens with no loss of correctness). Revisit only if
SpannerCG adds a compact result mode (signatures and call paths without
source), measured with this same harness. The larger lever on token use is
the standing per-session context in point 2.

Cleanup: the Omni container and the `amux-scg` colima VM were stopped and
deleted, the index was dropped with them, and the CLI config at
`~/.config/spannercg/` was removed.
