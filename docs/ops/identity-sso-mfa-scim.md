# Single sign-on, a second factor and SCIM

Governance PR 20. Code: `crates/amux-server/src/api/sso.rs`, `mfa.rs`, `scim.rs`; the sign-in
door's own factor is in `cloud/desktop/door.py`. All three feed the one identity model amux
already had: a person is an `org_members` row, and a signed-in browser is a used `org_invites`
row whose token is the `amux_member` cookie. Scopes, the ledger actor and offboarding read it
the same way, however the person signed in.

## Single sign-on (OIDC)

Set in `server.env` (owner-only keys; a worker cannot set them):

| key | meaning |
|---|---|
| `AMUX_OIDC_ISSUER` | the provider's issuer URL, e.g. `https://accounts.google.com`, `https://<org>.okta.com`, `https://login.microsoftonline.com/<tenant>/v2.0` |
| `AMUX_OIDC_CLIENT_ID`, `AMUX_OIDC_CLIENT_SECRET` | the app you registered with the provider |
| `AMUX_OIDC_REDIRECT_URL` | what you registered as the redirect; defaults to `https://<host>/sso/callback` |
| `AMUX_OIDC_SCOPES` | defaults to `openid email profile` |
| `AMUX_OIDC_JIT_DOMAINS` | comma list; a person from one of these domains who is not a member yet becomes one on first sign-in |
| `AMUX_OIDC_JIT_TEAM` | the team (id or name) such a person starts in; without it they start with no access |
| `AMUX_OIDC_ALLOW_UNVERIFIED_EMAIL` | `1` for a provider that never sends `email_verified` (some Entra setups); reported in `/api/sso/status` |
| `AMUX_SSO_SESSION_HOURS` | how long an SSO session lasts (12) |
| `AMUX_SESSION_HOURS` | how long a sign-in from an invite link lasts while nobody uses it. Unset: it does not end by itself. Strict security sets 336 (two weeks). An open amux tab counts as use. Once it ends the person needs a new invite, or company sign-in |
| `AMUX_SSO_REQUIRED` | `report` (default), `enforce` or `off` |

Members sign in at `/sso/login`. What is checked: the authorization code flow with PKCE S256,
a single-use `state` (ten minutes), a `nonce`, the ID token's signature against the provider's
published keys (RS256 or ES256 only), its issuer, audience and expiry, and `email_verified`.
The email must be an existing member's; anyone else is refused unless their domain allows
just-in-time provisioning. An offboarded member is refused. If the token's `amr` names a second
factor (`mfa`, `otp`, `hwk`, ...), the session counts as having proved one.

A sign-in finishes only in the browser that started it: `/sso/login` sets a `__Host-` cookie
holding the `state`, and `/sso/callback` refuses a `state` the browser does not hold. Each of the
two routes answers 30 requests a minute from one address, then 429.

`AMUX_SSO_REQUIRED=enforce` sends a member whose session came from an invite link to
`/sso/login` (API calls get 403 `sso_required`). It never touches the owner: the owner's bearer,
or the sign-in door's owner proof, is the break-glass path and always works.

### In Settings

Settings, Workspace access, Sign-in does the same without editing a file (`PUT /api/sso/config`,
owner only). The provider is read before anything is saved, and a change applies without a restart.
The same place lists who is signed in now, signs one person out (`/api/org/sessions`), and shows the
sign-in log (`/api/ledger?kind=identity`).

### For the apps on this server

A public HTML app that turns on sign-in (its Users tab) can offer "Sign in with amux" by linking to
`api/auth/amux`. A signed-in member returns to the app with an app token; anyone else signs in here
first. The app keeps its own users and roles, and an app password is never needed for them.

## A second factor (TOTP)

Anyone signed in (a member, or the owner) opens `/mfa` or uses `amux mfa enroll` / `amux mfa
confirm <code>`: the key goes into any authenticator app, the first code turns it on, and ten
recovery codes are shown once. The secret is sealed with the at-rest key (PR 18) and bound to
its person; recovery codes are kept as SHA-256 only; a code is good once. After 5 wrong codes in a row the
factor locks for 30 seconds, doubling with each further wrong code up to an hour (429
`mfa_too_many_tries`); a right code clears the count.

| key | values |
|---|---|
| `AMUX_MFA_POLICY` | `off` (no one enrolls), `optional` (default: a member who enrolled proves it once per session), `required` (every member session proves one) |
| `AMUX_MFA_ENFORCE` | `report` (default: counted, let through), `enforce` (a page goes to `/mfa`, an API call gets 403 `mfa_required`), `off` |
| `AMUX_MFA_STEP_UP` | `report` (default), `enforce`, `off` |

Step-up covers the owner's governance powers: the kill switch, placing and lifting a legal
hold, erasing a person, changing a worker capability (`AMUX_CAP_*`), issuing or revoking a SCIM
token, and resetting a member's factor. `amux mfa step-up <code>` (or `POST /api/mfa/step-up`)
returns a five-minute token; send it as `X-Amux-Step-Up`, or `export AMUX_STEP_UP=<token>` and
the CLI sends it. With `enforce` and no factor enrolled, those powers are refused until the
owner enrolls; turning the switch to `report` is the way back.

A lost phone: a recovery code, or the owner runs `amux mfa reset member:<email>`.

### At the sign-in door

The door (`cloud/desktop/door.py`) has its own factor, since it signs people in before amux sees
them. `sudo python3 /opt/amux-door/door.py totp <user>` prints an `otpauth://` link to add to an
authenticator; the sign-in form then needs the current code. Basic credentials for that account
carry it after the password (`user:password:123456`). `DOOR_MFA`: `off`, `optional` (default),
`required` (an account with no factor cannot sign in). Secrets live in `/etc/amux-door/totp`
(0600).

## Behind an AWS load balancer

A server in a private AWS network can let AWS sign people in. An Application Load Balancer sends
anyone without a session to a Cognito user pool, where a second factor is required, or on to the
company's own sign-in (Microsoft Entra, Okta) through Cognito. The server then checks for itself:

1. The load balancer adds `x-amzn-oidc-data`, its signed statement of who signed in.
2. `door.py` accepts a request only with that statement: ES256 against the key AWS publishes, signed by
   this exact load balancer (its ARN), for this client and issuer, not expired (it lasts about two
   minutes, and no clock difference is allowed for), with a verified email, on a connection from the
   load balancer's subnets.
3. An address in `AMUX_OWNER_EMAILS` is the owner. An address in `AMUX_MEMBERS` is that amux member.
   Anyone else is refused, however they signed in.

The password form, Basic credentials, the join page, `/_door/enter` links, trusted devices and the
door's own cookie are all off. A missing or malformed `/etc/amux-door/alb.json` refuses everyone.

`bootstrap.sh` sets it up:

| setting | meaning |
|---|---|
| `AMUX_EDGE=aws-alb` | this mode; the rest below is required with it |
| `AMUX_ALB_ARN`, `AMUX_ALB_REGION` | the load balancer whose statements count |
| `AMUX_ALB_CLIENT_ID`, `AMUX_ALB_ISSUER` | the Cognito app client, and `https://cognito-idp.<region>.amazonaws.com/<pool>` |
| `AMUX_ALB_LOGOUT_URL` | Cognito's `/logout?client_id=...&logout_uri=...`, where Sign out goes |
| `AMUX_VPC_CIDR` | the private network (/16 or smaller) |
| `AMUX_ALB_CIDRS` | comma list: the load balancer's subnets. Caddy, the firewall and the door each refuse a connection from anywhere else, this machine included, even with a true statement. Setup refuses a range the server itself is in |
| `AMUX_EGRESS_DOMAINS` | comma list: the only names a worker can reach, exact (`api.anthropic.com`) or with subdomains (`*.example.com`) |
| `AMUX_STAFF_USERS` | comma list: one Linux user per person for Session Manager, with no password and no sudo. `ssm-user` has no sudo either. A name taken off the list is closed |
| `AMUX_OWNER_EMAILS` | comma list |
| `AMUX_MEMBERS` | `email:global` or `email:group:<name>`, separated by spaces. The whole list: re-run without a name and that person is out |
| `AMUX_UPDATES=pinned`, `AMUX_IMAGE=ghcr.io/mixpeek/amux@sha256:...` | run exactly this signed image until a person names another |
| `AMUX_NO_DESKTOP=1`, `AMUX_NO_SSH=1` | no XFCE or RDP; no sshd, port 22 closed (use Session Manager) |

The load balancer needs: HTTPS to the server on 443 (the dashboard) and 8443 (apps), sign-in on both,
health check `GET /_door/health` over HTTPS on 443 expecting 200, for both, and rules on 443 that skip sign-in for `/pub/*`
and `/.well-known/apple-app-site-association` and nothing else.
The server decides again which `/pub/` paths are public.

**The second factor of someone who signs in through their company is the company's.** Cognito does not
ask for one again, and the statement does not say whether one was used. Their identity provider has to
require it (Conditional Access in Entra).

**The way out** (`cloud/desktop/egress.sh`). The workers' Linux user can open connections to this machine
only, and cannot look up names. Its one way out is Squid on `127.0.0.1:3128`, running as its own user:
`CONNECT` on 443, to a name in `AMUX_EGRESS_DOMAINS`, and only when that name is a public address. The
name is checked before it is looked up. Every request and refusal is a line in
`/var/log/squid/access.log`, and a worker that tries to go around it is logged by the kernel as
`[AMUX EGRESS]`. Anyone but Caddy and root who tries the sign-in door (port 8890) is refused, and logged with their uid as `[AMUX DOOR]`. `HTTPS_PROXY` and `NO_PROXY` are in `server.env`. Everyone else is denied by default too:
root and apt get 80 and 443 (Ubuntu's own mirrors are plain HTTP, signed), the door 443, and DNS goes to
the network's resolver. `systemd-resolved` is off, because it looks names up for any process that asks.
To change the list, edit `/etc/amux/egress` and run `edge-harden.sh`, or re-run setup.

**A session on the server** has no root. What needs it (an update, a new domain, reading a log) is an SSM
document run through Run Command, so AWS records who ran which one.

**Updating a pinned server:**
`bash /opt/amux/src/cloud/desktop/update.sh --to sha256:<digest>` as root. It checks that amux's CI built and
signed that image on main, runs `/etc/amux/pre-update` if root put one there (a backup), installs, checks
`/health` and the sign-in from outside, and puts everything back if either is wrong. The door, the Caddy
files and the agent CLIs come from the same image and commit. Each attempt is a line in
`/var/lib/amux-update/history.jsonl`. A database migration is not undone: restore the backup for that.

**A key for another system** that pushes work in (a page API key, `POST /api/page-api/<page>/api-keys`) can be
held to its one action and ends by itself: `{"name": "ticket feed", "routes": ["POST /work-orders"],
"expires_in_days": 90}`. Without `expires_in_days` a new key lasts 90 days; `0` means no end. Keys made
before this keep every route and no end. (An app's own token, `X-Amux-App-Token`, is for the app's
process on this machine: it is held to the actions the owner approved and has no end date.)

**Apps inside amux** get `X-Amux-Viewer`, the signed-in person (a member's email, or `owner`), on every
request, on every kind of server. A copy the browser sends is removed, on public links too. The app
listens on this machine, so a worker here can call it directly and claim any viewer: an app that acts
on the name should run where workers are sandboxed (`cli_sandbox.rs`), or check with amux.

## SCIM 2.0

The owner issues a token (`amux identity scim-token okta`, shown once; only its hash is kept) and
gives the provider `https://<host>/scim/v2` with that bearer.

| SCIM | amux |
|---|---|
| `Users` (create, get, list with `filter=userName eq "..."`, PATCH, PUT, DELETE) | members; `userName` is the email and cannot change |
| `active: false`, or DELETE | the offboarding of PR 13: sign-ins and invites revoked, schedules paused, sponsored workers back to the owner, standing approvals revoked, approved apps back to pending |
| `active: true` | the person may sign in again |
| `Groups` (create, get, list, PATCH members, DELETE) | teams; a person is in one team, so adding them to a group moves them |

A person or group made through SCIM starts with no access (`AMUX_SCIM_DEFAULT_TEAM` names a team
to start people in instead). The provider decides who is in; the owner decides what each team
sees, in Team settings. A provider changes only the teams it made: the owner's own teams,
Everyone included, and another provider's teams answer 403. It can bring back only a person it
removed itself; someone the owner or another provider offboarded stays out until they reverse it.

A provider is its token. To rotate one, issue the new token with the **same label** and revoke
the old one: the new token then keeps the old one's teams and people. A new label, or no label,
makes a new provider.

## What is recorded

Every sign-in (and refusal), enrolment, verification, step-up, reset, token change and SCIM
change is an `identity` ledger row: sign-ins as `member:<email>` with authority `oidc`, SCIM as
`policy:scim:<token id>` on behalf of the owner. Counters are under `sso`, `mfa` and `scim` in
`GET /api/contract/counters`.

## Not done

- Behind an AWS load balancer: an invite link from Team settings does not add anyone (people come from
  `AMUX_MEMBERS`), the amux CLI and the phone app cannot sign in (only a browser can follow the sign-in),
  and an app's WebSocket carries no `X-Amux-Viewer`.
- SSO behind the sign-in door: the door does not yet pass `/sso/` and `/scim/` through, so on a
  door host the provider's redirect and SCIM calls stop at the door.
- A tailnet sign-in has no cookie, so its session cannot be marked as having proved a factor;
  with `AMUX_MFA_ENFORCE=enforce` and a factor owed, such a member is refused and has to sign in
  by link or SSO instead.
- A dashboard screen for the SSO and SCIM settings (they are `server.env` keys and the CLI).
- Single logout (the provider's session ending does not end amux's before its 12 hours).
- WebAuthn / passkeys.

## One person across apps

Everyone who signs in is one row in `people` (`api/people.rs`), found by the issuer and subject of
their verified sign-in. "Sign in with amux" gives an app that person:

- Someone new to an app has the person's id as their user id, so it is the same in every app. A
  user from before keeps the id the app's data already names, and is tied to the person.
- `GET auth/me` and the app's users list answer `person_id`; a SQL route can bind `:person_id`. It is
  empty for an account made inside one app, which proves nothing about its address.
- The role and the block stay the app's own.
- A new email address is the same person. The same address with a new subject at the same issuer is
  a new person, who gets nothing of the last one's.
- `person_id` is this workspace's own. `global_person_id` (also `:global_person_id` in a SQL route) is
  the same in every workspace the person enters through the same provider, amux Cloud accounts
  included: it is worked out from the issuer and subject, so the workspaces exchange nothing. It is
  empty for someone who only ever came by an invite, and follows the provider they last used.

Logged as `verdict=person_identity_added`, with `how=new` or `how=linked`.
