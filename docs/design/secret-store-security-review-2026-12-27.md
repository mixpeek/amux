# Vault security review, 2026-12-27

Reviewer: mixpeek-security, at Ethan's request (relayed by import-users-ethan-mnwh).
Scope: source review of origin/main `crates/amux-server/src/api/vault.rs`,
`vault_secrets.rs`, `land_approvals.rs`, `human_proof.rs`, `worker_identity.rs`,
`cli_sandbox.rs`, `session_verbs.rs::admin_origin`, `groups.rs::hdr_worker` and
`docs/design/vault.md`. I opened no live vault data and sent no request to the live
vault routes. The single live read is the mode `GET /api/contract/counters` reports,
which holds no secret.

Every finding below comes from reading the code. None was exploited. Finding 1 needs a
throwaway-home test before anyone calls it proved; the fix list says which test.

## The four claims

| # | Claim | Verdict |
|---|---|---|
| 1 | Logins and cards are stored unencrypted (0600 file); secrets are AES-256-GCM; workers run as the same OS user | Confirmed |
| 2 | `fill_login` checks page host and active status only, with no per-worker or per-group scope | Confirmed, and the caller also picks which session's browser gets filled |
| 3 | A worker can obtain the owner bearer and pass `owner_only`, including reveal | Confirmed under the defaults. Finding 1 shows a shorter path that needs no bearer |
| 4 | Secret key names, notes and targets are unencrypted metadata | Confirmed; the AAD binds them but does not hide them |

Claim 1. `save_items` writes `items.json` as plain JSON at 0600 in a 0700 directory
(vault.rs header and `save_items`). `CARD_FIELDS` holds the full number, expiry and CVC.
Login items hold the password in `fields.password` (`create_login`, vault.rs:352).
Secrets are sealed with AES-256-GCM under a random nonce, with item id, key and scope as
associated data (vault_secrets.rs:15-21). The master key lives in the login Keychain,
or in a 0600 file under `AMUX_VAULT_KEYSTORE=file`. Workers run as the server's macOS
user, so a 0600 mode keeps out other users and nothing else. The module says so itself:
"an accident guardrail ... not a boundary against a hostile process".

Claim 2. `fill` (vault.rs:1498) takes `session` from the request body first and falls
back to the caller's header. `fill_login` (vault.rs:431) then checks `status == active`
and `host_allowed(page host, item.origins)`, and types the password. No check ties the
item to the caller, its group or the named session. Two consequences follow:

- Any worker can use any active login on a page of the right host.
- A worker can name another session in the body and have amux type a login into that
  session's browser. The card path does the same: its spend and approval bookkeeping is
  keyed by the named `session` (`refuse_if_held`, `gate_charge`, `spend_target`), so a
  worker can name a session that holds a one-time approval and spend it.

Claim 3. `reveal` (vault_secrets.rs:1763) calls `owner_only` (vault_secrets.rs:1087). For
a request with no worker header, that check passes when the request carries the owner
bearer, or when the host has no auth token at all ("owner by absence"). The bearer is
`~/.amux/auth_token` (config.rs:308), owned by the user every worker runs as.
`cli_sandbox::secret_paths` lists it, together with server.env, front-door-owner and
every `vault*` path. That list only blocks anything under `AMUX_CLI_SANDBOX=enforce`,
and the default is `report`. So by default a worker shell can read the bearer, drop its
session header, and call reveal, update, delete and activate as the owner.
`human_proof` does not help here: the owner bearer is its own proof of a human
(human_proof.rs header). Even with the sandbox enforced, a same-user process can ask the
Keychain for `amux-vault-master` and decrypt `secrets.json` offline. vault.rs and
vault.md both name this limit.

Claim 4. Each sealed record stores `key`, `scope`, `target`, `note`, `source`, `kind`,
`by`, `created`, `updated`, `version` and `key_fp` in clear next to `nonce` and `ct`
(vault_secrets.rs:1268). The reveal audit line logs key, scope and target too. That
tells anyone who can read the file which workers get which provider's credentials, and
when each was last rotated. It's low impact on its own and useful for targeting.

## Findings, ranked

### CRITICAL 1. A forged admin-lane name passes the secret store's owner check, with no bearer

`owner_only` in vault_secrets.rs:1088 returns Ok first when `admin_origin(headers)` names
an admin-group worker. `admin_origin` reads the name from `hdr_worker`, which returns
the raw `X-Amux-Worker` or `X-Amux-Session` header (groups.rs:100). The only thing that
binds that header to a real lane is `worker_identity`, and the live server runs it in
`report` mode (`GET /api/contract/counters`: `mode: report`, 273 would_refuse since
start). In report mode a request that claims a lane name without that lane's token is
logged and let through. Contract lanes are refused in every mode, so this works only for
an admin-group lane that is not on the contract. A worker in any group could then send
`X-Amux-Session: <admin lane>` to `POST /api/vault/secrets/{id}/reveal` and get the
plaintext, with no bearer and no file read. The audit line records the admin lane's name,
not the real caller.

The same `admin_origin` shortcut appears in vault.rs `non_owner_worker` (create, update,
delete, activate) and at vault_secrets.rs:1149 and :1481.

Test before calling it proved: a throwaway `AMUX_HOME` with one admin-group lane, one
plain lane and `AMUX_WORKER_IDENTITY=report`. From the plain lane, post reveal with the
admin lane's name and no token. Expected today: 200 with the value. Negative control: the
same request with `AMUX_WORKER_IDENTITY=enforce` is refused 403.

Fix, in this order:
1. Reveal, and any route that returns a value or activates an item, never accepts
   `admin_origin`. An admin-group lane acts with the owner's reach for scheduling and
   messages; reading the owner's plaintext credentials should take a person.
2. `admin_origin` trusts a name only when `worker_identity` verified that lane's token on
   this request, whatever the global mode. An unverified claim counts as an anonymous
   worker.
3. Switch `AMUX_WORKER_IDENTITY=enforce` once the 273 would-refuse requests are traced
   to their lanes.

### HIGH 2. The owner bearer is a file every worker can read under the default sandbox

This is claim 3. The bearer decides owner on reveal, item activation, grant approval,
held-send release, land approvals and pipeline decisions. Today any worker that reads
one file gets all of them.

Fix:
1. Make reveal and activation need a fresh human step the worker can't replay: a
   WebAuthn or passkey assertion from the dashboard (Touch ID on this Mac), checked
   server-side per request. Then the bearer alone stops being enough for those routes.
2. Turn on `AMUX_CLI_SANDBOX=enforce` for every lane that doesn't need home-wide reads,
   starting with outside-facing lanes (gtm, social, canvas, anything woken by a
   visitor's input).
3. Longer term, run workers as a separate macOS user with no read on `~/.amux`. That
   gives a real boundary, where the sandbox gives a rule set the process could escape.

### HIGH 3. Logins and cards sit in plaintext

This is claim 1. Card numbers, CVCs and site passwords are one `cat` away for any worker
outside the enforced sandbox, and the restic backup ships `items.json` to B2 inside the
backup's own encryption only.

Fix: seal `items.json` fields with the same AES-256-GCM scheme as secrets, AAD = item id
and kind, under the same master key. Decrypt only inside `fill`. Keep the CVC out of
storage where the merchant allows it, or under a separate key that needs the human step
from HIGH 2. Re-encrypt in place on first start, with a dry-run count first.

### HIGH 4. Logins have no per-worker scope, and the caller picks the target session

This is claim 2. Fix:
1. Give each login item an `allowed` list of lanes and groups, defaulting to empty
   (owner-only). `fill` refuses a caller not on it.
2. Take the session from the verified caller only. Drop `body.session`, or allow it only
   for the owner filling a named lane's page from the dashboard.
3. Key approvals and spend by the verified caller, so a named session can't spend
   another session's approval.

### MEDIUM 5. Login fills can submit to an attacker's form on an allowed host

`host_allowed` matches the page's own host suffix, which is the right check. Three gaps
remain:
- Any subdomain of an allowed origin passes, including a user-content host (for example
  `*.github.io` if someone lists `github.io`, or a customer subdomain on a SaaS that lets
  tenants host pages).
- The script fills the first visible password field and clicks a submit button. It never
  checks where the form posts (`form.action`), and a page on the right host can carry a
  form whose action points elsewhere.
- An `http:` page on the right host passes.

Fix: store exact origins (scheme, host, port), refuse `http:`, refuse a form whose
resolved action origin differs from the page, and warn at creation when an origin is a
known shared-hosting suffix.

### MEDIUM 6. Secret metadata is in clear

This is claim 4. Fix: move `note` and `source` inside the sealed payload. Keep `key`,
`scope` and `target` in clear, since delivery needs them without a decrypt, and say so in
vault.md.

### MEDIUM 7. Owner by absence when no auth token is set

With `state.auth_token == None`, every non-worker, non-member request is the owner
(vault_secrets.rs:1120). Refuse reveal and activation outright on such a host, even if
the other routes keep the current behaviour.

### LOW 8. The audit log records who the request claimed to be

`by` comes from `origin_name`, which is the raw header. Once finding 1's step 2 is in,
record the verified identity and whether a token proved it.

## The planned TOTP and sign-in addition

The plan: amux holds TOTP seeds in the vault, types the codes into the page itself, and
never returns a code or a seed to the worker.

My recommendation is yes, with these conditions. Without them it turns a stolen session
or a forged admin name into a full account takeover.

1. **Fix CRITICAL 1, HIGH 2, HIGH 3 and HIGH 4 first.** Today a seed added to `items.json`
   would sit in plaintext beside its password, readable by any worker, fillable by any
   worker, and revealable through a forged header. Ship none of this until those four are
   on main.
2. **Seed beside its password.** Keeping both factors in one store defeats the point of a
   second factor: anyone who takes the store has both. Seal the seed under a different key
   from the password, so one key leak gives one factor. Ideally that key is
   Keychain-protected with a user-presence ACL (Touch ID), or held by the Secure Enclave.
   For high-risk sites, keep the second factor off this Mac entirely: Ethan's phone or a
   hardware key, with amux asking him.
3. **Per-login worker scope.** Same `allowed` list as HIGH 4, defaulting to owner-only.
   A seed is never usable by a lane woken by untrusted input (a visitor's message, an
   inbound email, a web page), whatever the list says.
4. **Owner approval for high-risk sites.** Each fill of a code on these sites needs a
   fresh approval from Ethan's phone or the dashboard, bound to that lane, site and
   minute: banks and brokerages, payment and payroll processors, domain registrars and
   DNS, cloud consoles (AWS, GCP, Cloudflare), identity providers (Google Workspace
   admin, Apple ID, GitHub org owner), email accounts, and the password manager.
   One approval types one code.
5. **Passkeys.** Do not automate. A passkey is bound to the device and the user's
   presence; amux simulating that presence breaks what it guarantees, and macOS blocks a
   process from approving it silently anyway. Where a site offers both, let Ethan use the
   passkey himself and have the agent reuse the session afterwards (point 8).
6. **Recovery codes.** Never stored where a worker can fill them, and never automated.
   Keep them offline, or in the vault as reveal-only behind the human step from HIGH 2,
   with no fill route.
7. **Email and SMS codes.** Don't let a worker read them for itself. That route reads
   the owner's mailbox and messages, which the email boundary already bars. If amux
   supports it at all, a server-side reader fetches the one code from the expected sender
   within two minutes of a fill amux itself started, types it, and logs only that a code
   was used. Never for a password reset or a change to the account's own security
   settings.
8. **Session reuse.** Prefer one human sign-in followed by a stored browser session over
   automating 2FA on every run. Scope each session to one browser profile and one lane,
   expire it on the site's own schedule, and keep profiles for money and identity sites
   out of reach of general lanes (the existing `ethan-money` split).
9. **Audit and revocation.** Every code fill writes an audit line: verified caller, item,
   host, page URL path, time, approval id. Pending approvals live where Ethan sees them.
   One owner action revokes every seed and every stored session for a site, and the
   runbook names the site's own steps (rotate the TOTP seed, sign out other sessions).
   Alert on a code fill outside the lane's usual hours, a fill refused for host, and
   more than three code fills on one site in an hour.

### Never automate

- Changing a password, an email address, a phone number, the 2FA method or recovery
  settings on any account.
- Using recovery codes, or any account-recovery or "lost my device" flow.
- Approving a passkey or a push prompt meant for Ethan's own device.
- Adding a payee, raising a limit, or moving money above the vault's approval limit.
- Granting OAuth access to a new app from Ethan's identity provider account.
- Any sign-in where the site warns about a new device or location and asks the user to
  confirm it was them.

## Order of work

1. CRITICAL 1 steps 1 and 2 (small, local to `owner_only` and `admin_origin`), with the
   throwaway-home exploit test and its enforce-mode control.
2. HIGH 4 steps 2 and 3 (caller-bound session), then step 1 (per-login scope).
3. HIGH 3 (seal items), with a re-encrypt migration and dry-run count.
4. HIGH 2 step 1 (passkey step for reveal and activation), then the sandbox rollout.
5. TOTP, under the conditions above.

mixpeek-security will write the independent exploit test and negative control for each
fix from this review and the pre-fix code, per the AppSec release rule, and clear each
sha when both pass.
