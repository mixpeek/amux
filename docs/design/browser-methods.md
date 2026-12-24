# Browser methods: new ways to use a browser, added as configuration

Owner ask, 2026-10-17: browser use keeps getting better, so amux's browser use
should be able to adopt new methods as they come out. The test case was
OpAgent (codefuse-ai, Apache-2.0), a vision-language web agent. Two follow-ups
came in the same session: the route "frequently defaults to chrome CDP which
isn't right", and the work should be verified by replaying the browser
commands actually sent across amux.

## Two kinds of method

`browser-methods.toml` (repo root) is the registry. The owner overrides it in
`~/.amux/browser-methods.toml`, which workers cannot edit (boundaries.toml,
`boundaries-self`).

- **Backends** are where the browser runs: `amux` (the server's Chrome for a
  saved profile) and `cua` (the computer, a sandboxed desktop with a real
  window). `cdp` (a headless copy of a Chrome profile) left the ladder on
  2026-12-24; see "Two surfaces" below. A route tries them
  in `ladder` order. The driver holds them in one registry
  (`BACKENDS` in `scripts/browser-route-driver.mjs`), so a new backend is one
  entry with `start` and `verb`.
- **Agents** decide what to do. `amux browser route goal '{"task":"..."}'`
  hands a natural-language task to an agent, which drives whichever backend
  the route is on through the route's own screenshot and action verbs. An
  agent names a `protocol`, implemented by an adapter module
  (`scripts/browser-agents/<protocol>.mjs`, or the owner's own via `adapter`).
  An adapter is two pure functions: `request(step)` builds the model call from
  the screenshot, task and recent history, and `parse(reply, step)` turns the
  answer into one action in amux's neutral vocabulary, or a final answer.

The loop, the browser, coordinate scaling, the trajectory log and the safety
rules are shared, so a new agent costs an adapter and a registry entry. The
adapter is where a better model plugs in. Nothing in the loop assumes a
particular model, which is the ethos question this design answers: when the
next agent is better, it is one file away.

## OpAgent

`scripts/browser-agents/opagent-v1.mjs` ports OpAgent's single-model mode
(`opagent_single_model/model_interface_llama_cpp.py`): the same 15-tool list,
the same prompt, and the same reply parser. Two tests keep it honest against
the published code. `tests/fixtures/opagent-v1-prompt.txt` is OpAgent's own
Python output for a two-step history, and the JS prompt must match it byte for
byte. `tests/fixtures/opagent-v1-parse.json` holds the Python parser's results
for five replies, and the JS parser must agree on each.

Serving it locally (INT4, about 20 GB of memory, so check `amux resources`):

```bash
# llama.cpp with Metal; OpAgent.Q4_K_M.gguf and mmproj-f16.gguf from
# https://modelscope.cn/models/codefuse-ai/OpAgent-32B-Q4
llama-server --model OpAgent.Q4_K_M.gguf --mmproj mmproj-f16.gguf \
  --port 18080 --ctx-size 4096 --n-gpu-layers 99
```

Then enable it in `~/.amux/browser-methods.toml`:

```toml
[[agent]]
id = "opagent"
enabled = true
# endpoint = "http://<gpu-host>:18080/v1/chat/completions"   # for remote hardware
```

Every agent ships disabled. An agent sees what the browser shows, signed-in
pages included, so pointing it at a remote endpoint sends those screenshots
there. That decision belongs to the owner.

## Why the route kept landing on CDP

Measured on 2026-10-17 from two days of server logs: all 13 CDP routes
followed one cause. The amux backend answered 409 because another session
already ran the same profile (12 of 13 times `mixpeek-general` holding
`owner`). The ladder then dropped to the CDP rung, which is not the human's
live Chrome. It is a headless copy of the Chrome profile, made once (Oct 8 on
this machine) and never refreshed, so its sign-ins age.

The fix is join. `POST /api/browser/start` with `join: true` (which the route
sends) opens a NEW tab of the caller's own in the browser already running the
profile. The browser already has the live sign-ins. The joiner never adopts
the owner's tabs. A joiner's stop closes only its tab and leaves the browser
running (`browser_joined`, `browser_join_released` verdicts). The route falls
to CDP only if joining fails, or when a caller passes `"join": false`.

A second finding came from replaying real commands. A route started without a
profile always opened the saved default. `amux browser for` named
`owner-tailspin` for the Tailspin app, yet the route opened `owner` and
landed on a sign-in page. Now a start with no profile uses the same selector
as `amux browser for` (`site_choice` in `api/browser.rs`), and the receipt
records `profile_chosen_by` (`named`, `site` or `default`).

## Two surfaces (2026-12-24)

Owner: workers get "stuck when they could've just tried a different
computer/browser/cdp r whatever approach. Ideally no cdp just computer and
browser use".

Measured over 2026-12-10 to 12-24, from `session_events`: 376 of 1,450 route
starts were refused for asking for a visible window, and 323 of those were
followed by the same start, refused again (median 0.6 s later). 368 came from
one caller, the Claude account reader (`scripts/claude-rotate.py`). The advice
shown on a bot check was itself to open a visible window. `advance` was used 47
times, and could reach the computer only for profiles where someone had
switched it on.

What changed:

- The ladder is `amux`, then `cua`. The `cdp` backend's code stays for an owner
  whose own `ladder` names it and for routes opened before the change, which
  now advance to the computer.
- The computer is on unless the owner turned it off. `allow_cua` is true, false
  or unset. A saved `false` is kept as off: the settings form always wrote the
  checkbox, so an old `false` may only mean nobody ticked it, and that cannot be
  told apart.
- A worker's `headless:false` runs without a window and says so
  (`window_note`). Nothing opens on the owner's screen, as before.
- A page that opens on a bot check moves to the computer once, if nothing was
  typed or clicked and the computer is already running. It never builds the
  computer inside a worker's `start`.
- Every failed call carries `next`, one command. The same call failing the same
  way three times carries `repeating`, naming the other surface. A refusal that
  is a rule (scope, an approval, the owner holding the browser) names none.

- `advance` opens the page the browser is on now. It used to open the page the
  route was started on.
- While a route is on the amux browser, the server answers `state`,
  `screenshot`, `action`, `navigate`, `status`, `keepalive` and `inspect` itself.
  Before, each one started a Node process (an `eval` step took 16 ms in the
  browser and 173 ms through the route, at the median of 3,000). `start`,
  `stop`, `advance`, `goal` and everything on the computer still go through the
  driver, and so does moving on from a failed step, which is never run twice.
  `browser_route_result` logs `served=in_process` or `served=driver`.

Verdicts: `browser_window_not_opened`, `browser_moved_to_computer`,
`browser_not_moved_to_computer`, `browser_route_next_named`,
`browser_route_repeating`. Which surface a model picks from these instructions
is measured by `evals/surface-choice/`.

## Verification

- `tests/browser-methods.test.mjs`: the adapter against OpAgent's fixtures,
  the request shape, the ladder rules and agent selection.
- `tests/browser-goal-e2e.mjs`: a real route and page, and an endpoint that
  answers in OpAgent's exact format. The page itself must record the agent's
  click. It runs once directly and once through the shipped endpoint, enabled
  by an owner override file.
- `tests/browser-routing-e2e.mjs` and `browser-routing-api-e2e.mjs`: the
  existing ladder suites, now asserting that a busy profile is joined and that
  `join: false` still reaches CDP and CUA.
