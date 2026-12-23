# Daily log sweep — the contract (AMUX-2605)

This is a contract for a MODEL, not automation: the sweep is an amux **scheduler**
entry that prompts a session to run these queries, judge the results, and file
board cards. Substrate: `_amux_request_log` (migration 0010), written by
`api/request_log.rs` for every `/api/*` request (exclusions: `/api/events`,
`/api/debug/*`, non-API static paths). `worker` is path-derived
(`/api/sessions/{name}/*`, `/api/workers/{id}/*`), so worker logs are a filter,
never a second log. Retention: `AMUX_REQLOG_RETAIN_DAYS` (default 14);
quick successful reads that name no worker go after `AMUX_REQLOG_ROUTINE_DAYS` (default 8).

All queries are GET against the rust origin. `SINCE=$(( $(date +%s) - 86400 ))`.
`total_matched` is the pre-limit count — use it for volumes; never infer volume
from a capped `events` page (limit max 2000). It is `null`, with
`total_matched_unmeasured` saying why, when the count ran past its time budget
(`AMUX_LOGS_COUNT_BUDGET_MS`, default 5000; AF-1044). A null is not a zero:
narrow `since`, or read the volume from `/api/logs/stats`.

**COVERAGE (changed 2026-08-09, AF-36 — read this before trusting an all-clear.)**
The table now carries BOTH origins. It used to hold only rust-served requests, and
on 2026-08-09 that was 1,494 rows against python's 129,940 in the same window —
1.1% of traffic — so the sweep reported "0 5xx, 0 auth failures, no latency
outliers" while 52 x 400, 3 x 401, 5 x 403 and a 3.3s board GET sat unseen on the
other origin. Every sweep below was correctly specified and structurally blind.
Discriminate with `answered_by`: `native` = rust, `python` = python origin,
`python-proxy` = proxied through. If a sweep ever returns zero 400s across a whole
day again, check `SELECT answered_by, COUNT(*)` before believing it — a
single-origin result is the tell that coverage regressed.

**Steps 1 and 2 are single calls to deterministic endpoints (AMUX-2610).** They
exist because the old shape of these steps — pull 2000 raw rows, group them,
compute percentiles, then grep mod.rs and read handlers to explain a 404/405 —
was a model burning tokens on pure computation (a real 405 diagnosis cost a
grep-the-router session; the owner: "we need deterministic tools in the api").
Ethos rule 2: spend the model on JUDGING the numbers, never on producing them.
The raw `/api/logs` queries in steps 3-5 and below remain the deep-dive
fallback when a finding needs row-level inspection.

**CLI publication failures do not make an HTTP request (ATE-136).** Also inspect
`~/.amux/logs/cli-install.log` for the current window: `cli_install_refused`
names the validation reason, `cli_install_failed` names the failed stage,
`cli_install_published` records each destination and checksum, and
`cli_install_complete` confirms the entire payload. Use `rg -a` when searching
the file. A missing file means no recorded installation, not a successful check.
If disk pressure prevents writing this audit, the installer reports
`cli_install_audit_unavailable` on stderr alongside the original verdict.

## The six sweeps, in order

1. **Errors: one call.** `GET /api/logs/analyze?since_h=24`
   Pre-grouped error rows (status >= 400) by (status, method, family,
   normalized target — ids collapsed, `/api/board/AMUX-123` ->
   `/api/board/{id}`), each with count / first / last / distinct_clients and
   one full sample row incl. `error_body`.

   **`error_body` is in the TABLE but not in the raw `/api/logs` RESPONSE.**
   `_amux_request_log` has an `error_body` column, and `row_to_event` does not
   emit it: the JSON fields are `action`/`actor`/`detail`/`req`/`resp`/`target`,
   and the path is `target`, not `path`. So the data exists and the deep-dive
   endpoint does not hand it to you. So grepping the deep-dive rows for a
   message you just read in `analyze` returns ZERO on a window that certainly
   contains it, and a zero there reads as "not happening" rather than "wrong
   field". Measured 2026-09-09: 26 rows at `min_status=500`, every one of them a
   pool timeout per `analyze`, and 0 of 26 matching a grep for the body text.
   Use `analyze` for WHAT the error said and the raw rows for WHEN it happened. 404/405 groups carry
   `routed_methods` (what IS mounted at that path, from the ROUTE_TABLE) and
   404s carry `nearest_routes`; the response ends with `verdicts` — a computed
   one-liner per 405 group that already states the conclusion (not routed /
   unknown path answered by the GET-only catch-all / routed NOW so the rows
   predate the running build). The judgment call is unchanged: 401/404 probe
   noise is not a finding; a 500 is always a finding; a verdict naming a
   missing route is a finding. Deep-dive fallback:
   `GET /api/logs?since=$SINCE&min_status=400&limit=2000` (raw rows).

   **Known-benign 404s — do not file these.** Some 404s are the product working
   as designed, and re-investigating them every day is a slow tax on this sweep:

   - `/api/stripe/status` (~3/day, dashboard UA). CLOUD-ONLY feature detection,
     not dead code. `_loadCloudPlan()` and `loadBillingSection()` in app.js both
     fetch it and hide their section on `!r.ok`, which is exactly what a
     self-hosted install should do — the comment above the first call says so.
     A 404 here means "self-hosted", not "broken".

   **Known-benign 400s — same rule, different status.**

   - `POST /api/git/staged-guard` -> 400 `{"error":"dir required"}` (~4/day,
     unattributed, `Python-urllib`). This is `scripts/install-hooks.sh:315`
     PROBING that the route exists: it posts an empty `{}` body on purpose and
     treats **400 or 200 as success** (`ok server routes POST
     /api/git/staged-guard (HTTP $code)`), because a 404 there means the guard is
     unrouted and therefore inert — the AMUX-1730 failure. The 400 IS the pass
     signal. The real guard cannot produce this row: `amux-staged-guard` computes
     `top` as `git rev-parse --show-toplevel ... or os.getcwd()`, so `dir` is
     never empty on the enforcing path. Read the count as "how many lanes ran
     install-hooks.sh today", not as a malformed client.

   Add to this list rather than re-deriving it. AF-32 was filed on this endpoint
   after checking only that it 404s on both origins — a true fact that supported
   the wrong conclusion, because the discriminator is not "does any origin serve
   it" but "does the CLIENT handle the 404 deliberately". Check the call site
   before filing a 404 whose caller is our own dashboard.

2. **Latency: one call.** `GET /api/logs/stats?since_h=24`
   Per family: count, p50_ms / p95_ms / max_ms (nearest-rank percentiles over
   the window's sorted latencies; the method is named in `percentile_method`),
   `actual_window_h` + `scan_truncated` — READ THESE BEFORE TRUSTING THE NORM,
   error_count, error_rate, proxy_count (strictly `python-proxy`), `origins`
   (per-`answered_by` counts — the coverage tell above, precomputed),
   distinct_workers, distinct_clients, plus `slow_outliers` (rows > 5x their
   family p50, capped 20) and `totals`. For the trailing norm, call it again
   with `since_h=192` and compare. Finding = today's p95 > ~2x trailing p95
   (use judgment on low-volume families; never conclude from n < 20 requests).

   **The trailing norm is SAMPLED, not truncated (AF-261, 2026-08-27).** `stats`
   reads at most 200,000 rows. When the requested window holds more than that it
   now takes every Nth row ACROSS THE WHOLE WINDOW instead of all of the newest
   ones, so `actual_window_h` reports the window you ASKED for and the norm is a
   norm again. The response says which mode it used:

   - `sampled` / `sample_stride` / `window_rows` — sampling happened, the factor,
     and the true pre-sample row count for the window.
   - `scan_truncated` — the answer covers LESS than you asked for. It is now
     FALSE while sampling, because a sampled read covers the whole window.
     Truncated and sampled are different facts and the response keeps them apart.

   **Family `count` is the SAMPLED count when `sampled` is true.** Multiply by
   `sample_stride` for volume, or read `window_rows`. The contract's "never
   conclude from n < 20" rule applies to the SAMPLED count, which is the
   conservative direction. Percentiles are unbiased under uniform sampling,
   which is why this is the right trade for a p95 comparison.

   Why it changed: on 2026-08-27 a single day exceeded the cap for the first
   time (214,320 rows, +74% in a day), so `since_h=24` and `since_h=192`
   returned the SAME 200,000 newest rows — identical `actual_window_h` of 21.52
   and every family's ratio exactly `1.00x`. The comparator was gone, and
   "1.00x everywhere" is the most reassuring output a dead check can produce.
   Raising the cap would only have deferred that to the next volume step.

   **`analyze` still truncates, and that is fine.** It filters `status >= 400`
   in SQL, so it scans error rows only — 511 on the day this was written against
   a 200k cap. Its cap binds when errors exceed 200k in the window, which is a
   different and much louder problem. Named here so the two endpoints are not
   assumed to behave the same.

   Read `actual_window_h` and BELIEVE it; it is no longer a number to route
   around. `analyze` carries the same field for the same reason.

   What that fix repaired, and why the field is worth trusting rather than
   ignoring: before it, truncation kept the OLDEST rows, so "the 8-day norm" was
   really days 8 through 5 — and the staleness was invisible. On 2026-08-22 that
   produced a FALSE FINDING this sweep was one step from filing: `/api/sessions`
   p95 read 6.46x over the "192h" norm on 42,230 requests, comfortably past the
   2x threshold with no low-volume escape. Against an honest untruncated 72h
   norm the same family was 1.07x. After the fix the truncated norm gives 1.09x,
   agreeing with the honest one. Every guard in this contract would have passed
   the false version through, because the window field claimed 8 days.

   Judge it on `actual_window_h`, NOT by comparing `totals.count` between the two
   calls. Comparing counts was the first version of this guard and it gives the
   WRONG answer in both directions: equal counts read as "vacuous" when the log
   genuinely spans one day, and DIFFERENT counts read as "usable" when the only
   reason they differ is the cap. On 2026-08-11 that guard reported the norm
   usable over what was really a 35h window.

   Say the real window in the summary — "p95 vs an 85h norm, not 8 days", taking
   the number from `actual_window_h` rather than from `since_h` — rather than
   reporting a comparison the reader will assume covers a week.
   Deep-dive fallback: `GET /api/logs?since=$SINCE&family=/api/board&limit=2000`.

   Routing questions along the way ("is PATCH mounted at X?") are answered by
   `GET /api/debug/routes` — the ROUTE_TABLE as JSON — never by a grep.

3. **Proxy volume — now zero, so ANY row is a finding.**
   `GET /api/logs?since=$SINCE&answered_by=python-proxy&limit=1` -> `total_matched`.
   `GET /api/debug/boundary` -> `proxied` is `[]` (49 native families) since the
   Python retirement, and there is no Python process left to proxy TO. So the
   finding is simply: **any `python-proxy` row timestamped after the cutover.**
   Cross-check the family against `proxied` — a row naming a family that is not
   even on that list is the same regression seen from the other side.

   Rewritten 2026-08-09 (AF-33) because the old condition — "record the number,
   finding = it ROSE VS YESTERDAY" — could never fire. Nothing persisted
   yesterday's number: the sweep is a scheduler prompt to a fresh session with no
   memory of the prior run, `/api/logs` takes only `since` and has no upper bound,
   so the comparison had no left-hand side. A check that cannot fail, sitting
   inside the sweep whose whole job is catching regressions (ethos rule 7).

   Note the fix is NOT "persist a baseline". The cutover made the baseline
   unnecessary: the expected value is now a constant zero, and a rule with a
   constant needs no history. Building a store to compare against would have been
   machinery in service of a question that had stopped being the right one.

   **Reading the residue correctly.** Rows can be pre-cutover and harmless. When
   this was written, 10 rows existed in the window, all `/api/scope`, timestamped
   19:07–19:36 against a cutover at 20:43 — historical, and they age out with
   `AMUX_REQLOG_RETAIN_DAYS`. Compare each row's `ts` against the cutover before
   calling it a regression; "10 proxy rows" alone is not a finding, and reporting
   it as one is how this sweep loses credibility.

4. **401/403 spikes by client IP.**
   `GET /api/logs?since=$SINCE&min_status=401&limit=2000`, keep status 401/403,
   group by `ip`. **`&ip=<addr>` is now a real filter** (added 2026-09-09) — use
   it to pull one client's whole history once the grouping names a suspect,
   which is what answers "has it recovered" rather than "is it failing now".
   It did not exist during the 2026-09-09 sweep and returned
   `ignored_params: ["ip"]` with `total_matched` = the whole log (222,564 rows
   under one address's name), which is the AF-521 shape: check `ignored_params`
   before believing any per-client number. Finding = any non-loopback IP with a burst (>20/day), or a
   loopback caller failing auth repeatedly (a broken token on a lane).

   **403 is not only an auth code here.** amux uses it for POLICY refusals too, so
   a 403 is usually a guard working. All three in the 2026-08-10 window were:
   `cannot delete pinned session — unpin first`, the same for archive, and a
   cross-lane `session 'X' may not report for 'Y'` refusing a deliberate probe.
   Read `error_body` before counting a 403 as an auth failure — the spike shape
   (one IP, many, fast) is the signal, not the status on its own.

5. **Sessions writing with no board trace.** One deterministic call:

   ```
   GET /api/logs/writers?since_h=24
   ```

   It returns every `amux_session` that made a mutating request in the window,
   with per-method counts, `first_ts`/`last_ts`, and a `distinct_writers` total.
   Cross-check `GET /api/board?done_limit=100000` for cards with that session
   updated in the window. Finding = a session doing MUTATING work whose board
   shows nothing in `doing`/updated: silent work (task-ledger rule violation),
   or a runaway loop hammering the API.

   **Three fields decide whether you may draw a conclusion at all.** Read them
   before the list, not after:

   - `actual_window_h` is the window the rows ACTUALLY cover. `24` asked for and
     `6.2` covered is a complete answer to a smaller question, and only this
     field says so.
   - `unattributed_mutations` is writes that named no caller. They belong to
     nobody, and the count is published unowned for exactly that reason. At
     ~7,708 unattributed reports a day (AF-67) a large number here is normal and
     is NOT evidence about any lane.
   - `scan_truncated` is true only if more than 500 distinct sessions wrote, in
     which case `writers` is a slice while `distinct_writers` stays the full
     count.

   **This step used to page and could not cover its window (AF-475).** It said
   "collect distinct `worker` values from `GET /api/logs?since=$SINCE&limit=2000`",
   which is 2,000 of 417,852 rows: measured 2026-09-04, that page spanned **0.85
   hours of the 24** it was characterising. The sessions it yielded were the ones
   that happened to be writing in the last fifty minutes, and this step's output
   is an accusation the qualifications below call "the expensive kind".

   Adding a `method=` filter to the page was the obvious cheaper fix and does not
   work. Measured from the aggregate over a full 24h window: 34,145 mutating rows
   out of 416,340. A 2,000-row page of mutating-only rows is 5.9% of the day's
   writes, roughly 1.4 hours of 24. Better than the 0.48% an unfiltered page
   reaches, and still not a window.

   The decisive number is the answer itself, not the ratio. On the same window
   the prescribed page yielded **12 sessions**; a hand-rolled 14-page walk yielded
   37; the aggregate yields **53**. A filter that closes as fixed while still
   naming a third of the writers is the worse outcome, because the next sweep
   inherits a closed card telling it not to re-check.

   Do not extrapolate coverage from one page's `page_span_h`. Traffic here is
   bursty enough that the newest page ran at ~2,400 rows/h against a 24h mean of
   ~17,300, so a span read off the newest page overstates coverage by 7x. Both
   this card's original estimate and its first correction were computed that way
   and both were wrong. `mutating_rows` and `n_considered` on this endpoint are
   whole-window counts and are the numbers to reason from.

   Three qualifications, each from a false positive this rule produced on
   2026-08-09 (AF-34). It accused a peer, and the accusation is the expensive
   kind — you cannot un-say "you are working off-ledger":

   - **Mutating methods only.** NOW ENFORCED BY THE ENDPOINT (`MUTATING_METHODS`),
     kept because it says why and because a server-side rule can still regress.
     `amux-homepage` was flagged on 105 requests with
     0 cards. All 105 were `GET/POST /api/sessions` — 103 GETs, every one a 200:
     polling and messaging, not work. Reading the board and peeking at lanes is
     not silent work, and under the old wording every idle observer looked guilty.
   - **No cards on this board at all = UNKNOWN, not silent.** Boards are
     per-instance. `amux-homepage`'s card (AH-70) is not on this board; it was
     `verified` on their own instance the same day. A worker with zero cards here
     is unmeasurable from here, and "unmeasurable" must not render as "violating".
     Same cross-instance root as AF-28 (`CARD:` ids are not one namespace).
   - **The board GET must be uncapped — but do NOT add `&archived=1`.**
     Plain `GET /api/board` caps done items (1,441 of 4,689 when measured), so the
     cross-check silently misses cards and invents silence; a related audit
     reported 48 missing cards that way when the real number was 1. `done_limit`
     alone fixes it: that response is already the union (4,766 rows).
     `archived` is a FILTER, not an include-flag — `archived=1` returns ONLY
     archived cards (2,553 rows, zero belonging to an active lane), which makes
     the cross-check worse than the bug it was meant to fix. This is written down
     because the first draft of THIS fix added `&archived=1` "to be thorough" and
     its own control caught it: the author's lane came back with 0 cards while
     holding 36. Adding a filter and removing one are each wrong half the time
     (ethos rule 1) — copy the predicate from something that works, do not
     re-derive it from what sounds careful.

   Before filing, confirm the worker has *any* card here. If it does not, the
   honest finding is "cannot evaluate from this board", not a violation.

   **Two more, both of which produced a false accusation on 2026-08-16 and were
   caught only by re-querying the store.** Neither is hypothetical; the first is
   this file's own rule, violated by someone who had just read it.

   - **Attribute on `amux_session` ONLY. Never fall back to `worker`.** NOW
     ENFORCED BY THE ENDPOINT: its query does not select `worker` at all, so the
     mistake is not available.

     **That is true of `/api/logs/writers`. On the raw `/api/logs` deep-dive
     below, use `amux_session=<lane>` — NOT `session=` (AF-521).** `session=` is
     deliberately `(worker OR amux_session)`, so it hands you the forbidden
     fallback under the name that reads like the safe one. Until 2026-09-06 the
     right filter did not exist at all and was silently dropped, which returned
     the WHOLE LOG: measured that morning, `session=fourthcoffee` gave 146 rows of
     which 137 were not fourthcoffee's, and `amux_session=fourthcoffee` gave 46,729 — every
     row in the window, under one lane's name. Every response now carries
     `ignored_params`; a non-empty one means your filter did not run and the
     rows you are holding are a superset, not an answer. Note that the old headline for this step said
     "collect distinct `worker` values" while this bullet forbade it, so a reader
     who followed the bold line did the forbidden thing. `worker`
     is PATH-derived (`/api/sessions/{name}/*`), so an UNATTRIBUTED report *about*
     lane X is tagged `worker=X` and reads as a mutation *by* X. That is what the
     header of this file means by "worker logs are a filter, never a second log".
     Using it as a fallback flagged `mixpeek-security` as working off-ledger on 5
     requests it never made — the store showed ZERO mutating rows for it. With
     7,708 unattributed reports/day (AF-67) this fallback manufactures a silent
     worker for every busy lane on the board.
   - **Test `max(created, updated)`, not `updated`.** A worker whose only board
     action was CREATING a card has `updated` unset, so an `updated >= since`
     check reads it as silent — exactly backwards, since minting a card IS the
     ledger working. And a card created FOR another session (delegation, which is
     normal and is how `amux` seeds work) is attributed to the target's `session`,
     not the creator's, so the creator looks idle on both fields. Check the
     request log for `POST /api/board` before calling anyone silent.

   - **`POST /api/git/staged-guard` is not work.** It is the pre-commit guard
     probing whether a commit is safe, so it is a mutating METHOD against a
     read-shaped endpoint, and a lane that only ran `git commit` shows up with
     nothing else. It has manufactured a false silent-worker flag in three
     consecutive sweeps (2026-08-16 creative-dna + humongous, 08-17
     cold-outbound, 08-18 amux-cloud + random — the last two did *nothing else*
     all day). Exclude it before flagging, the same way GETs are excluded.

   - **A lane that writes to a card it does not OWN is invisible to this check.**
     This is the general form of the two rules below and it produced THREE false
     positives in one sweep (2026-08-21): `mixpeek-general` (7 board PATCHes),
     `gtm-videos` (a card CREATE), `gtm-media-assets` (one PATCH). Verified at the
     cards: MG-1483 and MG-1484 carry `session='amux'`, GMA-84 carries
     `session='mixpeek-frustrations'` — all three were updated INSIDE the window,
     by lanes that do not own them. The cross-check keys on CARD OWNERSHIP
     (`card.session == lane`) while the evidence of work is WHO MADE THE REQUEST.
     Cross-lane board writes are normal and constant here: delegation, a reviewer
     acking someone's gate, a peer moving your card. Before flagging, look for the
     lane in the REQUEST LOG as the writer — `POST/PATCH /api/board*` with
     `amux_session = <lane>` — not for its name on the card.

   - **A card DELETE leaves no trace in the board snapshot.** `mixpeek-clustering`
     was flagged on 2026-08-20 for one mutating write with no board activity. That
     write was `DELETE /api/board/MC-1328 -> 200` — closing out a card IS the ledger
     working, but the cross-check reads `max(created, updated)` over cards that
     still EXIST, and a deleted card exists nowhere to be counted. The check is
     structurally blind to the one board action that removes its own evidence.
     Before flagging, look for `DELETE /api/board/` in the lane's writes, the same
     way you look for `POST /api/board` when `updated` is unset.

   - **`POST /api/sessions/<n>/commit-report` is not work either.** It attaches a sha to
     the in-flight card and is fired by the commit machinery, so a lane that only committed
     shows up with it and nothing else. FIFTH instance of this class, found 2026-08-22 by
     the sweep flagging its OWN author: `amux-frustrations` and `desktop` both came back as
     silent-worker candidates whose only non-excluded write was this.

     **STOP ENUMERATING AND MATCH THE SHAPE.** Five exclusions in, the pattern is stable and
     the list keeps needing another line: staged-guard, send, observed-edits, guard-outcome
     and commit-report are all REPORT endpoints — a mutating METHOD carrying a fact about
     work already done, fired by machinery rather than chosen by the lane. Before flagging,
     ask what the write WAS, not what its verb was. The list below is examples of the shape,
     not the definition, and a new endpoint of this kind does not need to be added here
     before the rule covers it.

   - **`POST /api/git/observed-edits` is not work either.** It is the AF-123 Bash
     hook pair reporting mtimes that moved during a command — fired on EVERY Bash
     call a lane makes, so a lane that only read files all day still posts dozens of
     mutating requests. It shipped 2026-08-21 and first appeared in this sweep on
     08-22, where `mixpeek-finances` came back with 20 "mutating writes", 3 of them
     this endpoint. Added here BEFORE it produces a false flag rather than after the
     fourth one, which is what staged-guard and `send` each cost. Same rule, and it
     now has three instances: **a mutating METHOD is not WORK, and every new
     hook-driven POST endpoint joins this list on the day it ships.**

   - **`POST /api/sessions/<n>/send` and `/api/workers/<n>/send` are not work
     either.** Messaging a peer is a mutating METHOD with no board consequence,
     so a lane whose only write that day was a relay reads as silent. Fourth
     instance of this false flag (2026-08-19, `amux-gtm`, one `send` to
     amux-cloud and nothing else). Same exclusion as staged-guard above — the
     rule generalises: **a mutating method is not the same as WORK. Before
     flagging, look at what the writes actually were.**

   **PAGE THE WINDOW — do not judge it from one capped read (AF-230).**
   `limit=2000` is the max, so a single call is a SLICE from the newest end:
   on 2026-08-26 that was 2,000 of 123,645 rows, spanning **0.48 hours** of the
   24 this step believed it was judging. This step decides whether a lane is
   working off-ledger, which the rules above call "the accusation you cannot
   un-say" — reaching that from 1.6% of the window is not a clean result, it is
   an unmeasured one.

   `/api/logs` now takes an UPPER bound too, so the window is walkable:
   `since < ts <= until`. Page backward until the rows run out, passing the
   oldest `ts` you received as the next `until`:

   ```bash
   SINCE=$(( $(date +%s) - 86400 )); UNTIL=$(date +%s)
   while : ; do
     page=$(curl -sk "$(amux url)/api/logs?since=$SINCE&until=$UNTIL&limit=2000")
     n=$(printf '%s' "$page" | python3 -c 'import json,sys;print(json.load(sys.stdin)["count"])')
     [ "$n" -eq 0 ] && break
     printf '%s\n' "$page" >> /tmp/sweep-pages.jsonl
     UNTIL=$(printf '%s' "$page" | python3 -c 'import json,sys;print(int(json.load(sys.stdin)["events"][-1]["ts"]))')
   done
   ```

   Every response now says whether it is a slice, so this is checkable rather
   than remembered: `truncated` (you are holding the newest `limit` rows, not
   the window), `page_span_h` (what the returned rows ACTUALLY cover), and a
   `note` naming the paging move. `total_matched` remains the pre-LIMIT count
   and is still the right answer for volume questions — page only when you need
   the ROWS across more than 2000 of them.

   If you do judge from a single page anyway, say the real span from
   `page_span_h` and say the step could not discriminate over the rest. A clean
   29 minutes does not speak for the other 23.5 hours.

6. **Status truth: does the card agree with the pane?** (AMUX-2646)
   `GET /api/health/invariants` (detail: `GET /api/debug/invariants`) — read the
   `status.agrees_with_pane` results. A `fail`
   names a lane whose card says `idle` while its pane is unambiguously mid-turn,
   with the report's state/age/source/origin in the evidence blob.

   This sweep exists because the incident it is named for was caught by a human
   looking at a terminal, and nothing else in amux could have caught it: a
   fabricated `idle` self-report (`source: stop-hook-test`, written onto a live
   working lane) outranked every other signal, and an `idle` report does not
   decay for 24h. There was no query that would have shown it — the report store
   was healthy, the derivation was healthy, the pane was healthy, and only the
   SEAM between them was wrong.

   **SAY HOW MANY LANES IT JUDGED, not just that it passed.** The check only
   reaches a verdict for a lane whose pane is unambiguously mid-turn, so its
   population is a handful, not the fleet: on 2026-09-06 it returned 3 pass and
   0 fail over THREE lanes out of ~50. "Step 6 clean" reads as a fleet
   all-clear and is a statement about three panes. `GET /api/debug/invariants`
   -> `latest_per_invariant` gives the per-entity rows the health summary
   collapses; count the `status.agrees_with_pane` entries there and report that
   number beside the verdict.

   Read the direction of the check before acting on it. Only `idle`-over-a-
   working-pane is a contradiction; `active` over a quiet pane is normal (a long
   tool call, a subagent) and is deliberately not flagged. If it ever starts
   firing on many lanes at once, suspect the DETECTOR (a Claude Code UI change),
   not the fleet — confirm against one pane by eye before filing per-lane cards.

   Same check, read-only, without the server:
   ```
   CARGO_TARGET_DIR=/tmp/amux-status-target cargo test -p amux-server \
     sessions_legacy::status_truth::live_fleet -- --ignored --nocapture
   ```
   It prints the fleet size, how many lanes painted inside the probe window, how
   many of those are mid-turn, the disagreement count, and the full status
   histogram. Read the histogram too: a disagreement count of 0 is also what a
   fleet that has flipped entirely to `active` would report.

Also skim `GET /api/logs/raw?lines=500` for server-log lines matching ERROR/WARN
— the tracing tail carries failures that never became a request row.

`sources` is a PARALLEL ARRAY to `lines`, not a field on each line, so
`if "server_log" in line` matches nothing and reports a clean tail:
`zip(d["lines"], d["sources"])`. And 500 lines is ~4 MINUTES at current volume
— a spot check, not a window. Say which it was.

## Standing checks — open verdicts a past sweep staked on a FUTURE window

A fix whose confirmation needs a natural specimen cannot be verified the day it
ships. Those land here, because the card that records them is a store this sweep
never opens (ethos rule 4: a tag where the reader does not look is no tag). Clear
a line when it resolves; do not let one rot unchecked.

- **2026-08-20: zero 504s of ANY kind in the 24h window** (`SELECT COUNT(*) ...
  WHERE status=504` -> 0). AF-86 below could not discriminate; not a pass.
  Re-checked 2026-09-03: still 0 across the whole window. Fourteen days with no
  specimen. Worth stating in the summary each time rather than silently carrying
  the line: a check that has never once had an input to judge is not accumulating
  evidence, and if this reaches a month it is worth asking whether the helper
  timeout path is reachable at all rather than continuing to wait for it.

  **HALF-ANSWERED 2026-09-06, and the half that moved is the one this line was
  really asking.** Still 0 in-window, but WIDEN THE QUERY before concluding
  anything about reachability — the 24h zero was hiding a live answer:

  ```
  curl -sk "$(amux url)/api/logs?since=$(( $(date +%s) - 14*86400 ))&min_status=504&max_status=504&limit=5"
  ```

  4 rows, all `POST /api/files/mdai/run`, latencies 150s-298s (carded
  AMUX-3966). So the 504 code path is DEMONSTRABLY REACHABLE and this check has
  a working probe; what is unproven is still the HELPER 504 specifically, which
  is AF-86's question and a different family. Keep the line, and stop treating
  the in-window zero as evidence about reachability — it never was. The general
  move: before asking whether a path is dead, ask the same question over the
  retention window, not the sweep window.

- **RESOLVED 2026-09-03 — the CDP wait now says WHICH way.** (Was: 2026-08-25,
  AMUX-3689.) Both open questions are answered, and the specimen check the line
  itself demanded is what makes that trustworthy rather than an empty family:
  `SELECT COUNT(*) ... WHERE path LIKE '/api/browser%'` returned **2,096 rows in
  the window**, so the family was live, not dormant.
  **(a)** Yes, `/api/browser` still 502s: 3 on `POST /api/browser/start`, 2 on
  `GET /api/browser/screenshot`.
  **(b)** Yes, the body names the poll outcome and the reason, which is the whole
  point of the fix. Verbatim from the `start` group's sample:
  `Chrome (pid Some(33823)) exited exit status: 0 before CDP on port 64178 came
  up — exit 0 is the delegation signature: another Chrome already holds this
  --user-data-dir. amux reconciles known orphans before launch (AMUX-3207); an
  untracked Chrome on this profile can still cause it. Try again, or GET
  /api/browser/status and stop it first.`
  That is a named cause with a named remedy, not the old flat "CDP never answered
  within 30s". The screenshot 502s carry their own distinct body
  (`WebSocket protocol error: Connection reset without closing handshake`), which
  is the same property holding on a second path.
  Note what this does NOT claim: the 502s did not stop, and the fix never promised
  they would — AMUX-3689 fixed the MESSAGE and hoisted a per-loop
  `reqwest::Client::new()`, and its commit explicitly does not claim the hoist was
  the cause. A separate line if the 502 RATE ever matters; this one was about
  whether the operator can tell the four failure modes apart, and they can.

- **AF-86 — helper 504 must report the TOTAL the caller waited.** On any 504 group
  for `/api/orchestrate/plan` or `/api/lookup`, read `error_body`. PASS is
  `no helper answered within 90s across 2 attempt(s): ...`. FAIL is the old
  `claude did not answer within 45s` on a row whose `latency_ms` is ~90000. The
  discriminator is that the number in the MESSAGE must match the row's
  `latency_ms` — exactly what disagreed on 2026-08-18 (90017ms vs "45s"). A
  synthetic timeout does not settle it: the unit test already proves the
  formatter (neuter-verified), what is unproven is that the LIVE path threads the
  real total through. **If no helper 504 appears in the window, say the check
  could not discriminate — an absent specimen is not a pass**, and zero helper
  504s is itself worth stating.

## Triage rule (mandatory)

Every finding becomes ONE board card (`amux board add --stdin`), containing:
the finding in one line, the exact query that found it (verbatim URL), the
numbers (count/p95/IP), and the suspected family/worker. No umbrella cards.
Nothing found = no cards and no message; do not file "sweep ran" noise.
