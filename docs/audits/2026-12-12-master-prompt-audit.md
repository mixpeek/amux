# amux through the "master prompt" (2026-12-12)

The owner asked (MSG, 12-12 08:52): "run the report and make suggestions", about
@gabriel1's master prompt (x.com/gabriel1/status/2130749150522114306). This
report applies it to amux. It changes nothing; every number below says how it
was measured.

**Summary:** amux has doubled in size since you asked for it to be simpler on
09-18. The rules every worker reads have grown faster than the code. The
things you ask about most are status and "this didn't work", so the next
step should be cutting, plus one status view, before anything new gets added.

## 1. Your real intent

Inputs: the 297 requests you sent to the seven amux-repo workers in the last 14
days (`amux requests --all --days 14`), newest weighted most. Read in full. I
also read the 09-18 KISS report and VISION.md.

In your words, roughly:

> amux is where I run the company with AI workers. I tell a worker what I want
> from my phone, it does the real work end to end (outbound, social, CRM,
> demos, the homepage), and I can see at a glance where everything stands. It
> should just work: what I see is current, my messages reach the right place,
> and I never have to babysit, re-ask or fix it by hand.

Most of the rest of the 297 is about where that intent breaks.

## 2. The top 5 things to question, ranked

1. **Is amux still getting simpler?** It is getting bigger, fast. Since your
   09-18 KISS ask (measured from git at the last commit before 09-18 vs
   origin/main today):

   | | 09-18 | 12-12 | growth |
   |---|---|---|---|
   | amux-server Rust | 269,287 lines | 565,741 lines | 2.1x |
   | API modules (`src/api/*.rs`) | 102 | 264 | 2.6x |
   | background jobs (`runtime_jobs/`) | 31 | 78 | 2.5x |
   | `session_verbs.rs` alone | 33,930 lines | 61,642 lines | 1.8x |
   | dashboard `app.js` | 44,515 lines | 89,142 lines | 2.0x |
   | bash CLI `amux` | 5,617 lines | 17,925 lines | 3.2x |

   The 09-18 report recommended measuring before cutting. Nothing was cut.
   The same pattern holds this week: 529 commits on main in 14 days, 305 of
   them titled "fix", 99 about tests or CI.

2. **Are the rules making workers dumber?** Every worker in this directory reads
   `~/.claude/CLAUDE.md` (66,685 bytes, about 16k tokens) at the start of every
   session. On top of that come the repo CLAUDE.md (6.8 KB), ethos.md (7.5 KB),
   the frustrations rule (11.3 KB), VISION.md (13.5 KB) and VERIFY.md (11.7 KB).
   Most of the global file is incident write-ups ("Measured 2026-09-04...").
   They explain why a rule exists, and every worker pays to re-read them on
   every turn. The master prompt's claim, "every time i give you a hard rule
   you lose like 10 iq", is a guess. The cost is real either way: about 30k
   tokens of instructions before any work starts.

3. **Is "status" a missing primitive?** 144 of your requests in 14 days ask
   some form of "what's the status", 11 of them to amux-orchestrator alone, in
   two days ("Status on each to-do item now?", "Are they all making
   progress?"). An orchestrator then reads peeks and summarises by hand. A
   question you ask that often should be a screen you can open.

4. **Do the knobs earn their place?** The code names 1,565 distinct `AMUX_*`
   environment variables. The server has 853 routes. There are 631 distinct
   `verdict=` strings, 2,926 schedules (591 enabled, 261 of those wake a model)
   and 235 registered workers, of which 59 have a live status. Each was
   reasonable when added. Nobody can hold the whole set in their head, and
   that includes the models working on it.

5. **Are workers spending turns on noise?** This lane's current transcript holds
   about 2,400 deploy-wake prompts. About 1,300 of them name another lane's
   commits, and each one costs a turn to answer "not mine". This is one
   example of a broader pattern: harness messages that wake a model when they
   do not need to.

## 3. Gap list

**What's missing**

1. One live status view of all work you handed out: who has it, the last
   action and its time, whether it is done, and whether it is on main. Today
   that is the orchestrator's to-do.md plus peeks.
2. A size budget. Nothing tells a lane, or you, that a change made amux bigger.

**What we think we have but don't**

3. "Simple." See the growth table above.
4. "Chat has the same powers as terminal." You asked this four times on 12-08
   and 12-09 ("chat should be separate from terminal but it should have
   access to all the same things").
5. "The alternative mailboxes are connected." 47 requests across all workers
   in 14 days mention the alternative mailboxes or connectors (keyword match,
   so approximate). Most of them are about connecting the mailboxes by hand.

**What should be good but is bad**

6. Main CI. AF-1804 has been red 77 times in a row since 12-09, so no `done`
   can reach `verified`.
7. Realtime UI. You asked for screens that update without a refresh, a model
   change that takes effect, and split view that works. All three are basics
   of a dashboard.
8. Answers to your 297 requests. 89 are still open, and many are questions
   that got a reply nobody recorded as closed.

**Blind spots**

9. Plaintext passwords sit in owner messages, in the request log and in history.
   Three requests in the 14 days paste mailbox address and password pairs,
   sent to amux, amux-app and mixpeek-finances. They should move into the
   vault, and those rows should be scrubbed.
10. Which routes and jobs are actually used. I could not measure this: the
    7-day `/api/logs/stats` call timed out, so traffic per route is
    **unmeasured** in this report.

## 4. Five options, from boring to wild

1. **Keep going as is**, with fixes as they come. Cost: the size curve continues.
2. **A freeze plus a cut week.** No new features for a week. Every lane
   deletes, and every land must shrink the code. Measure the result with the
   table in section 2.1.
3. **Cut the rules first.** Rewrite `~/.claude/CLAUDE.md` to under 10 KB: the
   boundary list and pointers. Move the incident stories to
   `docs/ethos-incidents.md`. This is cheap, reversible, and helps every lane
   the same day.
4. **Usage-driven deletion.** Log a hit counter per route and per job for 14
   days, then delete everything with zero hits from you or the fleet.
5. **amux v2 core.** Rebuild around the eight primitives you already named
   (board, workers, schedulers, filesystem, groups, memories, environment,
   messages) plus status. Port the features that are actually used and drop
   the rest.

**My pick: 3 now, then 4, with 2's rule while 4 runs.** Option 3 costs a day
and lifts every worker. Option 4 gives the evidence that option 5 would need,
and it often makes option 5 unnecessary. Option 5 is the right shape if the 14
days show that most of the 264 modules are idle.

## 5. Simplification plan, with numbers

| Step | Before | Target | How we know |
|---|---|---|---|
| 1. Global CLAUDE.md | 66.7 KB | under 10 KB | bytes; spot-check 20 random worker tasks the week after for rule misses |
| 2. Per-route and per-job hit counter, 14 days | 853 routes, 78 jobs, usage unknown | a list with zero-hit counts | `/api/debug/routes` joined with the counter |
| 3. Delete zero-hit routes and jobs | 264 modules | about half, guessed | the land gate's tests stay green |
| 4. One status view (board-backed, per handed-out task) | 144 status asks in 14 days | under 20 | `amux requests` count |
| 5. Deploy-wake only to commit authors, and only when a UI check is due | ~1,300 non-author wakes in one session | 0 | wake log |
| 6. Size budget in the land gate: report the line delta, refuse growth over N without a reason | none | every land shows +/- lines | the land report |
| 7. Fix AF-1804 before new work | red 77x | green | CI |

## 6. Checks run: proven or guessed

1. **Proven** (git at the last commit before 09-18 vs origin/main): the growth
   table in section 2.1.
2. **Proven** (`wc`): rule file sizes.
3. **Proven** (`amux requests --all --days 14 --json`, 2,123 requests; 297 in
   the amux repo): request counts and statuses.
4. **Guessed:** the "status" count uses a keyword regex. It probably overcounts
   a little and misses dictated variants.
5. **Proven** (`/api/schedules`, `/api/sessions`): schedule and worker counts.
6. **Proven** (grep of the code): 1,565 `AMUX_*` names. Some of these are
   output names, not knobs, so the knob count is lower. The count of knobs
   that are actually read is **unmeasured**.
7. **Approximate:** the deploy-wake counts come from this session's transcript
   file. Compaction re-reads may count a few of them twice.
8. **Unmeasured:** route and job usage (the stats call timed out). This is why
   step 2 of the plan exists.
9. **Guessed:** "rules make models dumber" is the source's claim. I have not
   measured it here.

## 7. Questions, in one batch

1. Do you agree with the intent in section 1, or is it missing something?
2. May I rewrite `~/.claude/CLAUDE.md` to under 10 KB (option 3)? It is shared
   by every lane and is your file, so I will not touch it without a yes.
3. A feature freeze while the 14-day usage count runs: yes or no?
4. The status view: on the board (one card per handed-out task, updated by the
   worker), or a page built from `amux requests`?
5. Should deploy-wakes go to commit authors only?

Or should I just go ahead and fix everything?
