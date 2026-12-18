# amux Cloud signup (serverless)

Owner design, 2026-10-17: a static signup page, Stripe Checkout, and one serverless function. No
control-plane server and no database. Each customer gets a standalone amux server.

| Piece | Where |
|---|---|
| Signup, welcome, billing pages | `site/start/` on main (GitHub Pages at amux.io/start) |
| The function | `worker.mjs`, Cloudflare Worker `amux-cloud` at https://cloud.amux.io (live Stripe) and `amux-cloud-test` on workers.dev (Stripe test mode, needs `x-test-key`) |
| Deploy | `deploy.sh live` or `deploy.sh test` |
| Server image | the newest Hetzner snapshot labelled `amux-golden` (`cloud/control/build_image.py --ref <sha>`) |
| End-to-end test | `e2e.mjs` (see below) |
| Offline tests | `node cloud/start/test-credits.mjs` (credits, concierge, abuse cases) and `node cloud/start/test-worker.mjs`: the real module against fake Hetzner, Cloudflare and Stripe, with injected faults |

Flow: the page hashes the password in the browser (scrypt, the door's format) and posts plan,
name, email and hash to `/api/checkout`. Stripe Checkout takes payment. On
`checkout.session.completed` the function creates the server from the golden image with
`/etc/amux/standalone.env` (domain and the one login) and the DNS record. The server's bootstrap
gets its own Let's Encrypt certificate and runs its first self-update. A cron every minute
sends the ready email as hello@amux.io once the server's `/_door/status` shows a commit, a
dashboard that loads and an update verdict. On `customer.subscription.deleted` it snapshots the
server (kept 30 days), then deletes the server and the record. A later signup never restores that
snapshot by itself, because Stripe never verifies an email address: a new order whose email owned
a kept snapshot gets a fresh server, and the snapshot's owner address gets a one-time link
(`/start/restore/`, 24 hours) that restores it onto the new server with a password chosen on that
page, only while the new subscription is live. Logged as `restore.offered`, `restore.done` and
`restore.refused`; the snapshot stays until it expires either way. Deleting the account from the
billing page (an emailed one-hour link) ends the subscription and erases everything at once.

`/api/billing` and `/api/delete` make hello@amux.io send mail to any address, so each is limited
per hour: 4 requests per address, 10 per client IP, and 60 sends in total. The counts live in the
`RATE_KV` KV namespace that `deploy.sh` creates and binds (`amux-cloud-rate-<mode>`); without it they
are per isolate and `ratelimit.memory_only` is logged. A refusal is HTTP 429 and `ratelimit.refused`.

Every value in a server's user_data is shell-quoted, and the email and password hash are checked
against the checkout formats again right there; a mismatch creates nothing and logs
`provision.refused_unsafe`.

Every step of provisioning is idempotent. If the webhook fails part way (no Hetzner capacity, a
DNS error), Stripe redelivers it and the cron's `reconcile()` finishes any paid subscription
whose signup is unfinished (its `pw_hash` is still in Stripe metadata). An order still
unfinished after 10 minutes emails hello@amux.io once. The cron also checks each ready server
every 10 minutes (reachable, updater healthy, backups on, DNS record right) and emails after two
failed checks in a row.

State lives in Hetzner labels (`amux-sub`, `amux-slug`, `amux-mode`, `amux-ready`, `amux-ending`)
and Stripe metadata. The password hash is removed from Stripe once the server exists.

## Activation and friction (is a paying customer stuck?)

Once an hour the cron reads each ready server's activation report, `GET /_door/report` on the
server's door (`cloud/desktop/door.py`, shipped to existing servers by their hourly self-update).
The request carries a two-minute token signed with the same per-server key as the app's sign-in
links (derived from `DOOR_ENTRY_SECRET`), with `scope: "report"` and no person in it, so it cannot
sign anyone in. Anything else gets a 404.

What the report holds, all counts or booleans:

| Section | Fields |
|---|---|
| signin | ever signed in, sign-in count, first/last sign-in time, last signed-in visit, failed sign-ins (24h), when counting began |
| model | which providers are connected (`claude`, `codex`, `gemini`... true/false) |
| workers | total, ever ran (used any tokens), active in the last 24h, running |
| tokens | tokens used today |
| board, schedules | card count; schedule count and how many are enabled |
| errors | error groups and errors in the last 24h (amux-server's own `/api/logs/analyze`) |
| version, disk | running commit; root disk used % |

What it never holds: message text, prompts, worker or file names, paths, emails, card titles,
schedule commands, keys or tokens. The door keeps only sign-in counts and times in
`/etc/amux-door/activity.json`, with no names or addresses. Each section reports `measured`, and a
section that could not be read says why instead of reading zero. Sign-ins are counted from the
door update onward (`tracking_since`), so a server older than that is never called "never signed
in"; it is flagged only after 24 counted hours with no sign-in and no signed-in visit.

Where it shows up:

- Labels: `amux-act` (the setup stage: `not_signed_in`, `no_model`, `no_worker`, `idle`, `working`),
  `amux-rep` (the hour the report was last read), `amux-errg` (yesterday's error-group count).
- `GET /api/ops` and the 13:00 UTC email: an `activation` row per server and a `friction` list. The
  email now also goes out when a customer is stuck. Rules: never signed in after 24h, no model after
  24h, no worker ever after 48h, error groups at 25 or more (or 10 or more and double yesterday's),
  10 or more failed sign-ins in 24h, disk over 85%. A server whose door has no report yet shows
  "no report" and is not counted as stuck.

Setup nudges to the customer, from hello@amux.io: a day after the server is created with no model
connected, how to connect one; three days in with no worker ever run, how to start one. Each goes
once per server (`amux-nudged`), at least a day apart (`amux-nudge-at`), and never to a server
older than 14 days. **Off unless the Worker runs with `NUDGES=on`** (`NUDGES=on cloud/start/deploy.sh
live`; a deploy without it turns them off again). Held nudges are logged as `nudge.held`. Every
nudge says to reply "stop"; when someone does, set the label `amux-nudge-off=1` on their server.

## AI credits

A customer pays for the server monthly and buys AI credit up front ($10 to $250). Codex workers spend
it at OpenAI's price with no markup; card processing (4.5% + $0.30) is its own line at checkout. At zero,
workers pause. Nothing is ever charged automatically. `credits.mjs` holds the ledger and the proxy.

**Claude is not sold this way.** Anthropic's terms for hosted Claude Code say the host may not "pay for,
resell, or intermediate Claude usage" for its users unless agreed otherwise
(https://code.claude.com/docs/en/legal-and-compliance, read 2026-12-18). Claude workers use the
customer's own account or key.

How it stays safe:

| Risk | What stops it |
|---|---|
| Spending more than was paid | Each call's highest possible cost is held before it is sent, in one transactional ledger per customer (a Durable Object). No hold, no call. |
| Using credit before paying | Credit is added only by a signed Stripe webhook (or the cron reading Stripe) for a payment marked paid, once per payment. Cards only, so nothing settles days later. |
| Stolen cards and disputes | 3-D Secure is asked for on every top-up. A new account can add $100 in 7 days and spend $50 a day for its first 30 days. A refund takes its credit back; a dispute or fraud warning also freezes the account. |
| Our key leaking | It is in the Worker's secrets. A server gets a token that can spend only its own balance, and it dies with the subscription. |
| Our bill running away | `HOUSE_DAY_USD` is a ceiling on every customer together (100 live, 5 test). Reaching it pauses credits and emails hello@amux.io. |
| Reaching other customers' data | Requests may not name stored files, responses, containers or prompts, and nothing is stored at OpenAI. |
| A free server for ever | Promotion codes are off (`PROMO_CODES=on` at deploy turns them on) and an order with nothing paid gets no server. A failed monthly payment is emailed on day one and ends the server after 7 days; `overdue_ok=1` on the subscription exempts it. |

When a server ends, unused purchased credit is refunded to the card by itself; the processing fee is not.

Prices are in `PRICES` (`credits.mjs`), whole nano-dollars per token. When OpenAI changes one or adds a
model, change it there, run `node cloud/start/test-credits.mjs` and deploy. Compare the ledger with the
bill in the OpenAI dashboard: every call is also logged as `ai.call` with its cost.

On the server, `crates/amux-server/src/api/ai_credits.rs` points Codex at the credits while Codex has no
key or ChatGPT sign-in of its own, and Settings > AI credits shows the balance and the switch.

`deploy.sh` reads `AMUX_CLOUD_OPENAI_KEY` (a project of its own, with a budget, is best), else
`OPENAI_API_KEY`.

## Concierge servers

https://cloud.amux.io/admin, for the addresses in `AMUX_CLOUD_ADMIN_EMAILS` (default hello@amux.io). It
emails a one-time sign-in link. From there: create a server (no Stripe, the customer is not emailed, the
password is shown once), set the AI included each month, pause AI, and delete a server with or without a
30-day snapshot. Included AI stops at the limit and renews on the 1st (UTC). Code: `admin.mjs`.

## Moving a local amux in

The customer is the server's owner (`AMUX_WEB_USERS` entry marked `owner`, no member token), so
the door's Basic auth with their email and password is all an import needs:

```bash
amux export                                    # on the local machine: amux-<host>-<date>.amuxmove.json
amux import amux-*.amuxmove.json --to https://<slug>.amux.io --user <email>   # dry run, then y
```

The password comes from `AMUX_IMPORT_PASSWORD` or a prompt, never argv. Import adds rows and
never overwrites; teammates (org members) are refused with 403. Format and rules:
`docs/design/cloud-self-service.md` section 7.1, `crates/amux-server/src/api/move_bundle.rs`.

## Testing it

Stripe runs an invisible hCaptcha on Checkout that holds back automated browsers (Playwright,
headed or headless, test or live mode). The visitor journey therefore runs in a real Chrome
through `amux cdp` (2026-10-17 run: paid to ready in 69 s, door sign-in, dashboard, portal
cancel, deletion in 97 s). `e2e.mjs` covers everything up to Checkout in Playwright and the rest
when Stripe lets it through.
