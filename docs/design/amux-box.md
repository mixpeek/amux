# amux box

A cloud machine for one goal, which ends on its own. Asked for on 2026-12-08 to replace
an always-on dev VM that cost about 22 USD a day.

```bash
amux box up --goal "run the mongo bench for I20" --check "./bench-done.sh" \
  --ttl 3h --size hm --grant bucket:bench-results:write
amux box ssh <id>
amux box ls
amux box down <id>
amux box receipts
amux box quote --size m --ttl 4h
```

The implementation is `scripts/amux-box.py`, installed beside the CLI like the grid helper.
`amux box` hands off to it. It uses the existing primitives: the expiry check is an amux
schedule (`kind: shell`), the goal check follows the `AMUX_GOAL_CHECK` contract, and
settings come from the environment (server.env, or the Scope tab per worker or group).

## How a box ends

| Trigger | Who enforces it | Works while amux is down |
|---|---|---|
| TTL (`--ttl`, 10m to 7d) | GCP: `--max-run-duration` with `--instance-termination-action=DELETE` | yes |
| Goal check passes (exit 0) | the reaper schedule, every 5 min, in the directory `up` ran in | no |
| Idle `AMUX_BOX_IDLE_MIN` (30) min: no login session and load under 0.3 | the box powers itself off (cron); the reaper deletes it | power-off yes, delete no (the TTL then deletes it) |
| `amux box down` | you | no |

Every ending runs the same teardown. It deletes the instance, removes each grant, deletes
the box's service account and removes the reaper. It then appends a receipt to
`~/.amux/boxes/receipts.jsonl` and sends it to the owning worker. A receipt carries
`measured: false` and the reason whenever the price could not be read. It never writes 0
USD in that case.

## Access

- **No public IP.** Outbound goes through the network's Cloud NAT.
- **IAP TCP tunnel with OS Login** (`gcloud compute ssh --tunnel-through-iap`).
  `block-project-ssh-keys=TRUE`, so project-wide keys in metadata never reach the box. This
  needs a firewall rule allowing tcp:22 from 35.235.240.0/20 to the tag `AMUX_BOX_TAG`
  (`amux-box`).
- **Tailscale, when configured.** With `AMUX_BOX_TAILSCALE_CLIENT_ID` and
  `AMUX_BOX_TAILSCALE_CLIENT_SECRET` set, `up` mints a key that is one-time, ephemeral,
  pre-authorised and tagged `AMUX_BOX_TAILSCALE_TAG`, and expires with the box. The key goes
  to the box over the IAP SSH session's stdin once the box answers, never in instance
  metadata (which the whole project and every process on the box can read); the box then
  joins with Tailscale SSH and the record switches to it.

## The box's own amux, inside the Boxes tab

A box is provisioned like an amux Cloud standalone server, privately: Caddy with
`tls internal` and the door (`cloud/desktop/door.py`) in front of amux, no public IP.
**Open** on a live box's card shows that whole UI inside the Boxes tab, with Back and Open in
new window above it (`crates/amux-server/src/api/box_ui.rs`).

- `POST /api/boxes/{id}/ui` (the owner only, like every box action; a worker or member gets
  403) starts an SSH local forward from `127.0.0.1:<ephemeral>` on this machine to the box's
  `127.0.0.1:<remote port>`: `gcloud compute ssh --tunnel-through-iap -- -N -L ...` with the
  record's project, zone and account, or `ssh -L` for a Tailscale box. Host key checking is
  gcloud's (or ssh's) and stays on. The remote port is the record's `ui_remote_port`, else
  `AMUX_BOX_UI_REMOTE_PORT`, else **443** (Caddy). Caddy must answer for the host `localhost`
  there, since that is the Host the requests carry.
- This server signs in at the door as the box's owner with the password provisioning leaves
  in `<AMUX_BOX_DIR>/<id>.owner.json` (`{"user": "...", "password": "..."}`, mode 0600; a looser
  mode is refused). The door's session cookies stay in the server's memory and go upstream
  with each request. The browser never holds them or the password.
- The box's UI is served at `/` on a port of its own from `AMUX_APP_PORTS`, through this
  server's TLS, so its SSE and terminal WebSockets work from the Mac and a phone. That origin
  opens only with the one-time token, traded for an HttpOnly cookie for that box alone.
- The tunnel is supervised: a dropped tunnel restarts (3 times), and it closes when the box
  ends, 2 minutes after Back with no use, or after `AMUX_BOX_UI_IDLE_MIN` (15) minutes unused.
- A failure is shown in the tab: the tunnel's own error, the door's refusal, a missing
  password file, or "nothing answers on the box's 127.0.0.1:443" for a box that is not an
  amux host.
- Verdicts: `box_ui_opened`, `box_ui_reused`, `box_ui_failed`, `box_ui_tunnel_exited`,
  `box_ui_released`, `box_ui_closed` (with `why`: `box_ended`, `released`, `idle`),
  `box_ui_door_signed_in`, `box_ui_door_failed`, `box_ui_door_session_lost`,
  `box_ui_secret_too_open`, `box_ui_refused`.

## Scope

Each box runs as its own service account, `amux-<id>`. That account holds only the
`--grant` entries:

- `bucket:<name>:read|write`: `storage.objectViewer` or `objectAdmin` on that bucket
- `registry:<location>/<repo>:read|push`: `artifactregistry.reader` or `writer` on that repository
- `role:<role>`: a project role, from an allowlist only. Every process on the box can use it
  (the instance has the cloud-platform scope), so `ROLE_ALLOW` names narrow roles:
  `logging.logWriter`, `monitoring.metricWriter`, `cloudtrace.agent`, `storage.objectViewer`,
  `artifactregistry.reader`, `bigquery.jobUser`, `bigquery.dataViewer`, `pubsub.publisher`,
  `pubsub.subscriber`, `run.invoker`, `aiplatform.user`, `cloudsql.client`.
  `AMUX_BOX_ROLE_ALLOW` adds roles, but never one `ROLE_NEVER` matches: the basic roles
  (owner, editor, viewer, browser), `iam.*`, `resourcemanager.*`, `orgpolicy.*`,
  `securitycenter.*`, `cloudkms.*`, `secretmanager.*`, `serviceusage.*`, `billing.*`, and any
  `*Admin` or `*Owner` role. A refused grant stops `up` before anything is made.

The account is deleted with the box.

## A box is an amux.io/start server in your own cloud, without the workers

Owner decisions, 2026-12-14: "Make sure amux box stuff uses the same Claude Code (with
account rotations), gemini, codex, grok etc. stuff as the local one"; "it should be a copy
of the amux server without all the workers. Same configurations however. Make sure its the
most secure connection possible too"; and "it should do the same thing as when creating an
amux account via http://amux.io/start I dont want to maintain different cloud deployment
workflows. Except amux box is BYO cloud (in this case my GCP)." This replaces the earlier
rule that no secret reaches a box unless the goal brings it: a box now carries this
server's provider keys and settings.

### The same path as amux.io/start

| amux.io/start (`cloud/start/worker.mjs`) | amux box |
|---|---|
| Hetzner server from the `amux-golden` snapshot | GCP instance in your project, Ubuntu 24.04 (no golden image on GCP yet, so bootstrap installs the packages on first boot, about 10 to 15 minutes) |
| cloud-init user-data: `/etc/amux/standalone.env` (0600) with `AMUX_DOMAIN` and `AMUX_WEB_USERS='<email>:<scrypt hash>:<email>:owner'` | the same file from GCP `user-data`, plus `AMUX_PRIVATE=1`, `AMUX_DOMAIN=localhost` |
| runcmd: `BOOT` (`bootstrap.sh` from the root-owned clone `/opt/amux/src`, else `/opt/amux/bootstrap.sh`) | the same `BOOT`, byte for byte (the test compares it with worker.mjs); `/opt/amux/bootstrap.sh` arrives as the `amux-bootstrap` metadata value because there is no image to carry it |
| password hashed in the browser | password made here, hashed here; the plaintext stays in `~/.amux/boxes/<id>.login.json` (0600) |
| ready: `/_door/status` has a commit, a dashboard that loads and an update verdict | the same check, read through an IAP SSH forward to the box's 127.0.0.1:443 |
| `amux import --to https://<you>.amux.io --user <email>` | `amux export --no-workers --settings-only`, then `amux import --to https://localhost:<forward> --user <email>` |

`AMUX_PRIVATE=1` is the one bootstrap option a box adds, because it has no public address:
Caddy signs with its internal CA (`tls internal`, no Let's Encrypt), binds 127.0.0.1 and
opens no HTTP redirect listener; amux (`AMUX_RS_BIND`) and xrdp listen on loopback; ufw
opens no web port; `/etc/amux/edge` reads `private`, so `update.sh` never opens 8443; and
`AMUX_PUBLIC_URL`, `AMUX_OAUTH_ORIGIN` and `AMUX_APPS_URL` stay unset (no public name to
build links on). The door, the owner sign-in, self-updates with rollback and the desktop are
the start server's.

### Provisioning steps

After the instance is created, `amux box up` runs these and prints `verdict=box_step_ok` or
`WARN verdict=box_step_failed` for each, kept on the box record:

1. **reach**: SSH answers (up to `AMUX_BOX_SSH_WAIT_S`, 300 s).
2. **ready**: `/_door/status` over the tunnel, up to `AMUX_BOX_READY_WAIT_S` (2700 s). A
   `BOOTSTRAP_FAILED` line in `/var/log/amux-standalone.log` ends the wait at once with the
   log's tail.
3. **import**: the move bundle without workers and without the owner's records (settings rows only), through the door as the owner.
4. **config**: what the bundle does not carry (below), over the SSH session's stdin, then a
   server restart and a health check. When `OPENAI_API_KEY` is set here,
   `codex login --with-api-key` reads it from stdin.
5. **accounts**: every Claude account the local rotation knows, signed in with the box's
   own token (below).

A failed step stops the ones after it, `up` exits 5 with `WARN verdict=box_provision_failed`,
the receipt carries `host.failed_steps`, and `amux box provision <id>` resumes. `--only
bootstrap` re-runs `BOOT` with this checkout's `bootstrap.sh`; `--only import|config|accounts`
runs one step.

### What moves, and what the bundle lacks

A box gets `amux export --no-workers --settings-only`: skins, board columns and skills. No
worker declarations and none of their work (cards, schedules, memories, Messages posts), and
none of the owner's records (CRM contacts and interactions, calendar, journal). `amux box up
--with-data` moves the records too (`--no-workers` only). The filter runs in the CLI, so it
trims any server's export whatever version it runs.

The bundle carries no env and no credential, by design. The config step carries the rest, and
only what an ALLOWLIST names (security review, 2026-12-14: the earlier denylist let 64 of 96
real keys through, cloud and ops tokens among them):

| Copied | Rule |
|---|---|
| model-provider keys: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `XAI_API_KEY` | the one kind of secret a box needs |
| their settings: `ANTHROPIC_API_BASE`, `ANTHROPIC_BASE_URL`, `GOOGLE_GENAI_USE_VERTEXAI`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION` | not secret |
| `AMUX_*`, `CC_*`, `CLAUDE_CODE_*` and `RUST_LOG` settings, from `server.env`, `~/.amux/amux.env` and `~/.amux/env/*.env` | only when the name is not credential-shaped (TOKEN, SECRET, PASSWORD, KEY, AUTH, COOKIE, PRIVATE...), does not name a person or account (EMAIL, PHONE, USER_ID, ACCOUNT, HANDLE...), is not host-specific (`HOST_ONLY`: this machine's URL, tunnel, alert channels, calendar feed, `AMUX_BOX_*`, `AMUX_CLOUD_*`, `AMUX_VAPID_*`) and the value is not a path here |
| prefs in `PREFS_ALLOW` (helper model, compaction, rate-limit and resume policy, theme, ...) | settings; the bundle carries only the skin prefs |
| `~/.amux/skills`, `~/.claude/CLAUDE.md`, `commands`, `skills`, `agents`, `~/.gemini/settings.json`, `GEMINI.md` | instructions and settings, minus any file whose name (`.env*`, `*.pem`, `*.key`, `*credential*`, `*secret*`, `*token*`, `auth.json`...) or content (provider, cloud and GitHub key formats, private keys, `name = <long value>` for token, secret, password or key) looks like a credential |
| top-level `model`, `model_reasoning_effort`, `model_provider`, `personality`, `service_tier` from `~/.codex/config.toml` | Codex settings; its tables name paths here |

Everything else stays here unless `--include-key KEY` (or `AMUX_BOX_CONFIG_INCLUDE`) names it,
which copies that one key. The box record lists each key kept here with its reason
(`config.denied`) and each file left out (`config.skipped`). Values go on the SSH session's
stdin into files of mode 600 owned by the box's `amux` user, never on a command line, in
instance metadata or in a log line. Never copied: worker env files, per-worker rules and
memories, logs, uploads, browser profiles, mail and calendar tokens, `~/.claude/settings.json`
(its hooks name scripts here) and every OAuth login file.

### Claude accounts: a box add-on

A start customer brings their own key; a box signs into every account this Mac's rotation
knows (`~/.amux/claude-usage/accounts.json`, `~/.amux/claude-accounts/*`), each with the
box's own token. claude.ai turns headless Chrome away and this server refuses a visible
window on the owner's screen, so the browser runs on the box: Chrome under Xvfb with its
DevTools port on the box's 127.0.0.1, forwarded over IAP to the same port here.
`cloud/desktop/claude-accounts.sh` drives it with `CDP_PORT` set and reaches the box's shell
through `SSH_CMD`; the emailed sign-in links are read through this Mac's amux email. The
browser and the forward are stopped afterwards. A folder already signed in is skipped.
This Mac's Claude, Codex and Grok OAuth files are never copied: their refresh tokens rotate
on use, so a copy can sign this Mac out.

### The connection

- No public IP, OS Login, `block-project-ssh-keys`, IAP to tcp:22.
- On the box, everything except sshd listens on loopback: Caddy and the door, amux, RDP.
- The dashboard is `https://localhost:<port>` through `gcloud compute ssh <id>
  --tunnel-through-iap -- -N -L <port>:127.0.0.1:443`, behind the door's sign-in. Caddy's
  certificate comes from its internal CA, so a browser warns once.

`amux box verify` checks each of these as its own line: the network tags are only
`AMUX_BOX_TAG`, every enabled ingress firewall rule that reaches the box admits only
35.235.240.0/20 to tcp:22 (a broader rule, such as the default network's
`default-allow-internal`, fails by name), amux answers and listens on loopback only, nothing
but sshd listens off loopback, and `/_door/status` reads ready over the tunnel. It also
reports per provider whether the CLI is installed and signed in, against how it is signed in
here, and how many Claude accounts are signed in against the local count. `--json` carries
`providers` and `door_status`, each with `measured`.

### What differs from this Mac, and why

- Codex here signs in with ChatGPT. The box uses `OPENAI_API_KEY` when it is set here, and
  is otherwise unsigned until someone runs `codex login --device-auth` on it.
- Grok signs in with its own login or `XAI_API_KEY`. Without the key here, the box's grok
  is installed but unsigned (`grok login --device-auth` on the box).
- Gemini uses the key in server.env (`GEMINI_API_KEY` or `GOOGLE_API_KEY`) and the copied
  settings; an OAuth login here is not copied.

### Not reused from amux.io/start

- The golden image: none exists on GCP, so restic, litestream, the fleet agent and baked
  packages are absent; bootstrap installs packages on first boot. Backups that a start
  server gets from its image do not run on a box.
- Billing, the account page, the app entry key (`AMUX_ENTRY_SECRET`) and the address
  allowlist: amux Cloud's, not needed for a private box.
- DNS and Let's Encrypt: a box has no public name.

### Opting out

`--bare` makes the old empty machine (Debian, startup script only). `--no-accounts` (or
`AMUX_BOX_CLAUDE_ACCOUNTS=0`) skips the Claude sign-ins.

## Your files, repos, secrets and GitHub access

Added 2026-12-14 (owner: "How does it work with a local disk? I have tons of files locally", and
mxp-tailspin's request for one secret and one repository).

| Flag | What the box gets | How |
|---|---|---|
| `--dir PATH[:DEST]` | a local folder at `~/DEST` | git's view of a repo (tracked plus untracked, minus ignored), never a credential-shaped file. Up to `AMUX_BOX_TUNNEL_MAX_MB` (1024) over the IAP session; above it through a bucket in the box's project that only the box's account reads, deleted after the transfer and again by teardown |
| `--repo OWNER/NAME[:DEST]` | a clone at `~/DEST` | an installation token limited to those repositories with contents:read, sent on stdin and used as a git header from the process environment; no clone keeps it |
| `--grant secret:NAME[@PROJECT]` | read access to that one Secret Manager secret | `secretAccessor` bound on the secret itself. A name that does not exist is refused before anything is made. Removed at every ending and listed in the receipt |
| `--grant github:OWNER/REPO:read\|push` | git access to that one repository | an installation token for that repository (contents read, or contents and pull requests write for push), sent over SSH stdin to a 0600 file read by a git credential helper scoped to that repository's URL. Never in metadata, a command line, a log or the receipt. It lasts an hour; the reaper renews it every 40 minutes while the box runs, and it dies with the box |

`amux box pull ID PATH [--dest DIR]` brings a path from the box's home back here, and never
writes over an existing folder without `--force`. `amux box provision ID --only files --dir ...`
or `--only github` adds to a running box.

## Spend

- **Spot by default.** `--standard` gives an on-demand machine.
- **Price.** Read from the Cloud Billing catalog (per vCPU, per GB of RAM and per GB of
  balanced disk, in the zone's region), cached for a day.
- **Labels.** Every box carries `owner`, `end-date`, `cost-per-day-usd-cents`, `amux-box`,
  plus `AMUX_BOX_LABELS` (for example `cost-center=ci`), so a company's spend controls can
  attribute and cap it.
- **The day's limit** (2026-12-26). `AMUX_BOX_FLEET_USD_DAY_MAX` holds what boxes cost today in every cloud: what ended and
  running ones have used since midnight, plus what running ones and the new one may still use before midnight. Over it, `up`
  exits 3 with `verdict=box_refused_day_limit` and the numbers. A box with no known price is refused while a limit is set
  (`box_refused_unpriced`). Two starts at once are checked one after the other. Until then only Google machines were counted,
  and Modal boxes came to about 176 USD on 2026-12-21 under a limit of 50.
- **Cap check.** `AMUX_BOX_CAP_CHECK` is a shell command. It runs before anything is made,
  with `AMUX_BOX_OWNER` and `AMUX_BOX_USD_DAY` in its environment. A non-zero exit refuses
  the box (exit 3, `verdict=box_refused_over_cap`). Unset, `up` says
  `verdict=box_cap_unchecked`.

## Settings

| Name | Default | |
|---|---|---|
| `AMUX_BOX_PLACE` | | where boxes run, by name (Places, above) |
| `AMUX_BOX_PROJECT` | (required on Google Cloud) | GCP project |
| `AMUX_BOX_ZONE` | `us-east1-b` | |
| `AMUX_BOX_ACCOUNT` | the gcloud default | `gcloud --account` |
| `AMUX_BOX_NETWORK`, `AMUX_BOX_SUBNET` | `default` | needs Cloud NAT for outbound |
| `AMUX_BOX_IMAGE` / `AMUX_BOX_SNAPSHOT` | Debian 12 | a snapshot gives a warm disk |
| `AMUX_BOX_SERVICE_ACCOUNT` | | an account made ahead of time, for a project that reserves account creation: the box runs as it, teardown leaves it, one box holds it at a time |
| `AMUX_BOX_DISK_GB` | 50 | |
| `AMUX_BOX_LABELS` | | `k=v,k=v` |
| `AMUX_BOX_RM_TAGS` | | resource-manager tags at create, `<project or org>/<key>=<value>,...`; an IAM condition or deny exception can match these, not labels |
| `AMUX_BOX_CAP_CHECK` | | shell command |
| `AMUX_BOX_IDLE_MIN` | 30 | |
| `AMUX_BOX_REAP_EVERY` | `every 5m` | |
| `AMUX_BOX_TAG` | `amux-box` | network tag for the IAP rule |
| `AMUX_BOX_DIR` | `~/.amux/boxes` | state and receipts |
| `AMUX_BOX_SSH_WAIT_S` | 300 | how long provisioning waits for SSH |
| `AMUX_BOX_CONFIG_INCLUDE` | | denied keys to copy anyway, comma-separated |
| `AMUX_BOX_CLAUDE_ACCOUNTS` | 1 | 0 skips the Claude sign-ins |
| `AMUX_BOX_READY_WAIT_S` | 2700 | how long `up` waits for /_door/status to read ready |
| `AMUX_BOX_OWNER_EMAIL` | this server's `AMUX_OWNER_EMAIL` | the box's owner login |
| `AMUX_BOX_REPO` | this checkout | where `cloud/desktop` is read from (origin/main's bytes when present) |

Sizes: `xs` e2-standard-2, `s` e2-standard-4, `m` n2-standard-8, `hm` n2-highmem-8,
`l` n2-standard-16, or any machine type.

GPU sizes (owner, 2026-12-14): `gpu` g4-standard-48, `gpu2` g4-standard-96, `gpu4`
g4-standard-192, `gpu8` g4-standard-384. G4 is NVIDIA's RTX PRO 6000 (Blackwell): one
96 GB GPU per 48 vCPUs and 180 GB of RAM. Measured in us-east1 on 12-14 from the Cloud
Billing catalog, g4-standard-48 is about 3.40 USD an hour on demand and 0.97 spot; the
GPU is inside G4's per-core and per-GB rates, so `amux box quote --size gpu` prices it.
A GPU box differs from a CPU box in three ways, all automatic:

- it boots from Hyperdisk Balanced (`hyperdisk-balanced`), because G4 takes no
  Persistent Disk (`AMUX_BOX_DISK_TYPE` overrides);
- it stops for host maintenance (`--maintenance-policy=TERMINATE`), because a GPU
  machine cannot live-migrate;
- it boots the Deep Learning VM image with CUDA 12.9 and NVIDIA driver 580
  (`AMUX_BOX_GPU_IMAGE` overrides; `AMUX_BOX_IMAGE` still wins over both).

Its startup logs `box_gpu_ready` with `nvidia-smi -L`, or `box_gpu_missing` when the
driver did not load. Boxes boot with Secure Boot on; if the driver is refused there,
`box_gpu_missing` says so on the first box, and turning Secure Boot off is the owner's call.

What the owner sets, once: GPU quota for G4 in the project and region (often 0 until
requested), and an `AMUX_BOX_CAP_CHECK` that admits a GPU box's quoted USD a day. G4 is
in us-east1-b, the default zone, and most other US zones; spot capacity for GPUs is
scarce at times, and `--standard` asks for an on-demand machine.

## What the account running it needs

The account in `AMUX_BOX_ACCOUNT` needs these roles on the project:

- `compute.instanceAdmin.v1`
- `iam.serviceAccountAdmin`
- `iam.serviceAccountUser` (to attach the box's account)
- `iap.tunnelResourceAccessor`
- `compute.osAdminLogin`

It also needs the right to set IAM on each bucket and repository a grant names, and a
reader role on the Cloud Billing catalog (any authenticated account can read it). The tests
are in `scripts/test-amux-box.sh` (fake gcloud; covers the cap refusal, isolation flags,
grants, every ending and the receipts, host provisioning, the config copy and its deny
list, that no secret value reaches argv, and verify's per-provider report). It also needs
`compute.firewalls.list` for verify's firewall check (`compute.securityReviewer` or any role
that reads firewall rules).

## Example: a company's settings

A company puts its project, labels and cap script in the group scope of the workers that
use boxes, and nothing about it lives in amux:

```
AMUX_BOX_PROJECT=<project>
AMUX_BOX_ACCOUNT=<ops service account>
AMUX_BOX_LABELS=cost-center=ci
AMUX_BOX_SNAPSHOT=<warm checkout snapshot>
AMUX_BOX_CAP_CHECK=<script that exits 1 when $AMUX_BOX_OWNER is at its daily cap>
```

## Places: which cloud, and whose

A place is one cloud account with a name. Boxes run on Google Cloud, GKE, Modal or AWS, in our
account or a customer's, and the name says which:

```bash
amux box places                 # the places, and what each one is missing
amux box places acme --check    # ask that cloud who we are there, and whether a box may start
amux box up --place acme --goal "..."
```

`~/.amux/boxes/places.json` holds them. `settings` takes the `AMUX_BOX_*` names that say where a box
runs or as whom; `places` names any that are missing or do not belong.

```json
{
  "ours":       {"provider": "gcp",   "title": "Our project", "ours": true, "settings": {"AMUX_BOX_PROJECT": "my-project", "AMUX_BOX_IMPERSONATE": "boxes@my-project.iam.gserviceaccount.com"}},
  "acme-gcp":   {"provider": "gcp",   "title": "Acme (their GCP)",  "settings": {"AMUX_BOX_PROJECT": "acme-prod", "AMUX_BOX_IMPERSONATE": "amux-boxes@acme-prod.iam.gserviceaccount.com", "AMUX_BOX_SUBNET": "boxes"}},
  "acme-aws":   {"provider": "aws",   "title": "Acme (their AWS)",  "keys": {"ANTHROPIC_API_KEY": "ACME_ANTHROPIC_KEY"}, "settings": {"...": "written by --aws-stack, below"}},
  "modal":      {"provider": "modal", "title": "Modal", "ours": true, "settings": {"AMUX_BOX_MODAL_PROFILE": "team", "AMUX_BOX_MODAL_ENVIRONMENT": "main"}}
}
```

**Who runs where.** `AMUX_BOX_PLACE` in the Scope tab, or "Runs in" on the New box form.

- On a worker or a group it is a rule. A customer's group sends every box to the customer's cloud, and
  `--place` or `--provider` for anywhere else is refused (`verdict=box_place_refused`).
- For everyone it is the default, and `--place` wins.

This is a guard against a mistake. A worker that holds cloud credentials of its own can use them without
`amux box`; what a worker may do in a cloud is that cloud's to say.

**What a box gets of ours.** In a place marked `"ours": true`, what every box gets: this server's settings,
instructions, sign-ins and model keys ("What moves", above). In any other place, none of it
(`verdict=box_guest`). `keys` gives such a box its own model key: the name on the box, and the name it has in
this server's `server.env`. Without one, its goal worker has nothing to sign in with, and says so.

**Nothing is borrowed.** Inside a place, every setting that says where or as whom comes from the place.
One it leaves out is an error, never our own value: with `AMUX_BOX_PROJECT` set for everyone, a customer's
place without a project would have put their box in ours. Limits (`AMUX_BOX_CAP_CHECK`, idle minutes, disk
size, labels) still come from the scopes. A box's record keeps its place, so it can be ended after the place
changes.

**A customer's Google project.** They make a service account with the roles in "What the account running it
needs", let your account act as it (`roles/iam.serviceAccountTokenCreator`), and allow tcp:22 from
`35.235.240.0/20` to the tag `amux-box`. The place names that project and account.

## AWS

A customer, or you, runs one template once per account and region. It makes a role that can start and end
boxes and nothing else, a network nothing can connect into, and a sweeper that ends each box at its time.

```bash
aws cloudformation deploy --stack-name amux-boxes --template-file cloud/aws/boxes.yaml --capabilities CAPABILITY_NAMED_IAM \
  --parameter-overrides TrustedPrincipal=arn:aws:iam::<your account>:role/<your role> ExternalId=<openssl rand -hex 24>
amux box places acme --aws-stack amux-boxes --aws-region us-east-2 --aws-profile <profile> --aws-external-id-file <file> --title "Acme (their AWS)" --check
```

- **The shared word** (`ExternalId`) is required. The side that starts boxes makes it, one per account, and gives it
  to whoever runs the template. `places.json` keeps it, readable by you alone.
- **Longest time.** `MaxHours` is 24 unless the template is told otherwise, and never over 72.
- **Network.** `Subnet` and `Vpc` use a private subnet the account already has, and then it costs nothing while
  no box runs. Without them the template makes a small network whose NAT gateway costs about 33 USD a month.
- **An account made by `bootstrap.yaml`** needs no administrator for this: its deploy role creates the stack with
  `RolePrefix=<Name>-svc-boxes PermissionsBoundary=<BoundaryArn>`, and both roles carry that boundary.
- **Spot** needs the account's spot role once: `aws iam create-service-linked-role --aws-service-name spot.amazonaws.com`.
  Without it, use `--standard`.

- **Which account is checked first.** A place names its AWS account. Credentials for any other stop with
  `verdict=box_wrong_account` before anything is made.
- **Access.** SSH through EC2 Instance Connect, the counterpart of Google's IAP: AWS signs the caller in, and
  the security group admits tcp:22 from that endpoint alone. The key is made for one box and deleted with it.
  AWS closes a tunnel after an hour; the Boxes tab opens another.
- **How it ends.** A sweeper in that account ends every box at the time in its tag, checked every 5 minutes with
  no part of amux running, and ends any box with no readable time or older than `MaxHours`. The role that starts
  boxes can neither change a running box's tag nor reach the sweeper. The machine also shuts itself down at that
  time or when idle, and shutting down deletes it. Where the sweeper is off, no box starts.
- **What it may do in AWS.** Nothing: the role that starts it can pass no role to it. Bucket, registry, secret
  and role grants are Google Cloud's and are refused; `github:` works.
- **Sizes.** xs `t3.large`, s `t3.xlarge`, m `m7i.2xlarge`, hm `r7i.2xlarge`, l `m7i.4xlarge`, gpu
  `g6.2xlarge`, or any type the template's `InstanceTypes` allows.
- **First boot** takes longer than on Google Cloud: the setup goes over SSH, because EC2's boot data is small
  and readable by anyone who can describe the machine.

## Modal

`amux box up --provider modal` (or `AMUX_BOX_PROVIDER=modal`) runs a box as a Modal Sandbox through
`scripts/amux-box-modal.py`. Everything above that is not Google Cloud specific is the same code: the
goal check, TTL (the sandbox timeout), idle stop (the sandbox idle timeout), reaper, receipt, settings
copy, `--dir`, `--repo`, `pull` and the GitHub grant. Bucket, registry, secret and role grants are refused.

- **Image.** The published amux image (amux, Claude Code, Codex, Gemini, node, git) plus Caddy, the
  door and `cloud/modal/box-entry.sh`. Built once and reused by id (`~/.amux/boxes/modal-image.json`),
  rebuilt when the recipe (base image, door, entry script) changes.
- **Layout.** No systemd, so `box-entry.sh` starts what bootstrap.sh would: amux as the `amux` user on
  127.0.0.1:8824 (`AMUX_AUTH_TOKEN=none`, `AMUX_RS_PORT=8824`), the door on 127.0.0.1:8890, and Caddy
  on :8080 behind Modal's TLS tunnel. A request that has not signed in gets 401.
- **Commands.** Modal's exec, bytes both ways; `amux box ssh ID` opens a shell there.
- **Price.** Modal's list prices of 2026-12-26 (`MODAL_LIST`; its page gives no GPU price for Sandboxes, so the Functions one is used).
  `AMUX_BOX_MODAL_RATES=<cpu core-hour>,<GiB-hour>[,<GPU-hour>]` replaces them. Use above what was asked for is billed too and is not counted here.
- **Python.** `AMUX_BOX_MODAL_PYTHON` names the Python with the Modal SDK; by default the
  `uv tool install modal` environment (run as x86_64 on an Apple-silicon Mac whose wheels are).

## Jobs and images

`amux box job` runs one command on a machine that holds a commit, an image and nothing of ours (`scripts/amux-box-job.py`; the
plan is `pipeline-placement.md`). Modal is the first place.

```bash
amux box image connect ghcr.io/mixpeek/amux-land-runner:main --name land-runner   # pinned to the digest it has now
amux box image preload land-runner                                                # warm on Modal: 25 s once
amux box job --image land-runner --dir . --size l --ttl 40m --stage rust -- cargo nextest run -p amux-core
```

- **The answer** is `pass`, `fail` or `unmeasured`, as JSON on the last line and as the exit code (0, 1, 4; 3 is over the day's
  limit). A machine that never started, died or ran out of time is `unmeasured`. The code comes from a file the command leaves
  on the machine, so a lost connection never reads as a pass or a failure.
- **The commit** is what runs, never the working tree. For a repository anyone may read, the machine fetches the base from GitHub and
  gets only the difference; it compares the tree's hash before anything runs. Otherwise the commit is sent whole.
- **Nothing of ours:** no key, sign-in, setting, worker or address. `--env` refuses a name that reads like a credential.
- **Cost:** counted in the day's limit, with a receipt. The CPU and memory asked for are the most it can use.
- **Images** are kept in `images.json` with every digest they have had. A tag that moves changes nothing until `connect` is run again.
  Private registries are not supported yet.
- **`--put PATH[:FOLDER]`** sends local files that are not in the commit, beside it. Links, `.env` files and files that read like
  credentials are left out and counted (`verdict=box_job_put_left_out`).
- **`--volume NAME:/PATH`** mounts a Modal volume to read; `:rw` lets the job write it. Only a build of main should write what a change reads.

## GKE

`amux box up NAME --provider gke` runs a box as one Kubernetes Job with one pod, in a cluster and
namespace somebody else owns, through `scripts/amux-box-gke.py`. Use it when the data must stay in
that cluster. It works on any cluster `kubectl` has a context for; the node-pool check below is the
only part that reads Google Cloud.

A GKE box is a plain container with a scratch volume. It carries no amux server, no worker and no
sign-ins, so `provision` answers "not supported for gke", and the goal check, idle stop and
settings copy above do not apply.

**What it never makes.** A namespace, a node pool, a service account or an IAM binding. Those belong
to the cluster's owner and go through that cluster's own change path. `up` reads first and stops,
naming the missing piece:

- the namespace or the service account does not exist;
- this identity may not create Jobs there (it prints who the caller is and who the target expects);
- a Secret named by `--env-from-secret` does not exist;
- no node can take the pod. It says which: a taint with no `--toleration`, too few GPUs on the
  matching nodes, or no matching node and a pool with autoscaling off. When no node matches and the
  pool cannot be read, it stops unless you pass `--allow-pending`.

The pool is read with `gcloud container node-pools describe` when the selector names
`cloud.google.com/gke-nodepool` and the context is a `gke_<project>_<location>_<cluster>` name.

**The Job.** `restartPolicy: Never`, `backoffLimit: 0`, `activeDeadlineSeconds` from `--ttl` (4h),
`ttlSecondsAfterFinished` from `--keep-finished` (1h), an `emptyDir` at `/scratch`, and the entry
`sleep infinity` or your `--script`. CPU and memory are set as both request and limit; `--gpu N`
is an `nvidia.com/gpu` limit. The Job and its pod carry `amux.io/box=<id>`,
`amux.io/owner=<worker>`, `amux.io/delete-after=<date>` and each `--label`. The id is `box-NAME`.

A Job that runs one command and ends takes `--command` and `--args` in place of the sleep. Each
occurrence is one argument (`--command python3 --command /app/run.py`), or one occurrence holds a
JSON list. `--args` alone leaves the image's own entry point in place. The rest of what a cluster's
rules may ask of a pod:

| Flag | Config key | In the Job |
|---|---|---|
| `--command`, `--args` | `command`, `args` | the container's `command` and `args` |
| `--env KEY=VALUE` | `env` | plain `env`. For values anyone may read: a name that reads like a credential is refused. `{name}`, `{id}`, `{image}` and `{namespace}` in a value are filled in |
| `--working-dir DIR` | `working_dir` | `workingDir`; `image` keeps the image's own (default: the scratch volume) |
| `--host-alias IP=name[,name]` | `host_aliases` | `hostAliases`, for a pod with no DNS |
| `--automount-token true\|false` | `automount_token` | `automountServiceAccountToken` |
| `--pod-label k=v` | `pod_labels` | a label on the pod only |
| `--annotation k=v`, `--pod-annotation k=v` | `annotations`, `pod_annotations` | annotations on the Job and its pod, or on the pod only |
| | `ttl_annotation` | names an annotation the provider fills, on the Job and its pod, with the box's end time (now plus `--ttl`, RFC 3339 UTC). A caller cannot set it, so it cannot disagree with the deadline. `request --start-within T` (24h) adds the time the starter has, and `up --from-request` refuses a request whose end time has passed |
| | `max_ttl` | refuses a `--ttl` above it |
| | `required_labels` | label keys every Job must carry; `up` and `request` stop when a flag or the target sets none |
| `--run-as-user UID` | `run_as_user` | the pod's `runAsUser`, and `runAsNonRoot` for any UID but 0 |
| `--image-pull-policy P` | `image_pull_policy` | `imagePullPolicy` |
| `--cpu-limit`, `--memory-limit` | `cpu_limit`, `memory_limit` | limits above the requests |
| `--ephemeral-storage`, `--ephemeral-storage-limit` | the same names | local disk request and limit |
| `--scratch-size 10Gi` | `scratch_size` | the scratch `emptyDir`'s `sizeLimit` |
| `--shm-size 2Gi` | `shm_size` | a memory-backed `emptyDir` at `/dev/shm` |
| `--completions N` | `completions` | `completions` (1) |
| | `enable_service_links`, `grace_s`, `dns_options`, `security_context` | `enableServiceLinks`, `terminationGracePeriodSeconds`, `dnsConfig.options`, the container's `securityContext` |
| | `require_digest` | refuses an image named by tag |

**Secrets and data.** Nothing secret goes on a command line, because a cluster's audit log keeps
every `kubectl exec` argument. `--env-from-secret NAME` references a Secret that already exists,
and it is looked up with kubectl's default table output, which holds no data. Input for a command
goes on stdin (`send --stdin`, `send --file`, `send --dir`). The box's logs are read only by
`amux box logs ID`.

| Verb | What it does |
|---|---|
| `up NAME --provider gke ...` | reads, then `kubectl create -f -` with the Job on stdin. `--dry-run` prints the Job and calls nothing |
| `ls --provider gke --context C --namespace N` | the cluster's Jobs with the `amux.io/box` label, each with its state (Pending, Running, Succeeded, Failed) and age. Plain `ls` shows this machine's records, and reads a GKE box's state and age from its cluster |
| `targets` | the named targets in the config file (`ls --targets` too) |
| `request NAME --target T ... --out DIR` | writes the Job and its start command to a folder for the identity that may start it. Creates nothing |
| `up --from-request DIR` | starts exactly the Job a request folder holds |
| `ssh ID [-- CMD]` | `kubectl exec`; a shell with no command |
| `send ID [--stdin] -- CMD` | `kubectl exec` with your stdin passed in. `--file F --to /path` and `--dir D --to /path` copy in |
| `pull ID PATH... --allow PREFIX` | tar over `kubectl exec`. Every path and every file in the archive must sit under an allowlisted prefix (`--allow`, or `--pull-allow` at `up`); links are left on the box |
| `logs ID [--tail N] [--follow]` | `kubectl logs` of the Job's pod |
| `results ID --from gs://bucket/prefix --dest DIR` | copies what the Job wrote to a bucket, with `gcloud storage cp` (or `gsutil`). Only under a prefix in the target's `result_allow`. A finished pod takes no exec, so `pull` cannot reach it |
| `verify ID` | the Job exists with its labels and deadlines, and its pod is running (or why it is not). For a finished Job: how it ended, and whether its node pool is back to zero nodes. `--pool` checks the pool alone |
| `down ID` | `kubectl delete job --dry-run=server -o name`, then the delete, as two calls. `--dry-run` stops after the preview. Writes a receipt |
| `reap ID` | deletes the box once its delete-after day has passed |
| `reap --provider gke --context C --namespace N` | the same for every box of yours in the namespace; `--all-owners` includes other workers' |
| `quote --provider gke` | an hourly estimate from the config's prices |
| `provision` | not supported for gke |

The cluster ends a box by itself at its deadline and removes the finished Job, so a GKE box has no
reaper schedule. Run `reap` for boxes that should go sooner than that.

**Config.** A JSON file: `--config`, else `AMUX_BOX_GKE_CONFIG`, else `~/.amux/boxes/gke.json`. A
flag wins over the file, the file over `AMUX_BOX_GKE_CONTEXT`, `AMUX_BOX_GKE_NAMESPACE` and
`AMUX_BOX_GKE_IMAGE`.

```json
{
  "context": "gke_my-project_us-central1_my-cluster",
  "namespace": "batch-jobs",
  "image": "us-docker.pkg.dev/my-project/tools/runner:2026-12",
  "service_account": "batch-runner",
  "node_selector": {"cloud.google.com/gke-nodepool": "gpu-l4"},
  "tolerations": ["dedicated=gpu:NoSchedule"],
  "pull_allow": ["/scratch/out"],
  "prices": {
    "cpu_hour": 0.031,
    "memory_gib_hour": 0.0042,
    "gpu_hour": {"l4": 0.71, "default": 0.71},
    "machine_hour": {"g2-standard-8": 0.85}
  },
  "mutation_gate_cmd": "~/.amux/hooks/tenant-gate.sh {context} {namespace} {what}",
  "mutation_gate_namespaces": ["mixpeek-*", "ephemeral-*"]
}
```

**Price.** `quote` and `up` print an estimate: CPU, memory and GPU at the config's hourly prices, or
one node's price with `--machine`. `prices.node_hour` is for a pool that gives each box a node of its
own: the whole node is the box's cost. The cluster's owner pays for the node, so this number is a guide
to what the box costs them. With no prices it reads unmeasured.

**The mutation gate.** `mutation_gate_cmd` names a command that must pass before a create or a
delete in a namespace matching `mutation_gate_namespaces` (every namespace when the list is empty).
`up`, `down` and `reap` run it themselves, with `{context}`, `{namespace}` and `{what}` filled in,
and go on only when it exits 0. A gate that refuses, times out or is not on the machine stops the
command with nothing changed. `--gate-ack` is still accepted on old command lines and decides nothing.
`AMUX_BOX_GKE_GATE_CMD` and `AMUX_BOX_GKE_GATE_NAMESPACES` (comma-separated) set the same from the
Scope tab.

### Example: a GPU Job in a tainted pool

The cluster's owner has already made namespace `batch-jobs`, service account `batch-runner`, Secret
`hf-token` and a node pool `gpu-l4` tainted `dedicated=gpu:NoSchedule`.

```bash
# 1. Read the Job. Nothing is created and no cluster is called.
amux box up embed-1 --provider gke \
  --context gke_my-project_us-central1_my-cluster --namespace batch-jobs \
  --image us-docker.pkg.dev/my-project/tools/runner:2026-12 \
  --cpu 8 --memory 32Gi --gpu 1 --gpu-type l4 \
  --node-selector cloud.google.com/gke-nodepool=gpu-l4 \
  --toleration dedicated=gpu:NoSchedule \
  --service-account batch-runner --env-from-secret hf-token \
  --ttl 6h --delete-after 2026-12-31 --label purpose=embeddings \
  --pull-allow /scratch/out --dry-run

# 2. Make it: the same line without --dry-run, plus --wait 600 to wait for the pod.

# 3. Send a script in on stdin and run it.
amux box send embed-1 --file ./run.sh --to /scratch/run.sh
amux box send embed-1 -- sh -c 'cd /scratch && sh run.sh > run.log 2>&1 &'
amux box ssh embed-1 -- nvidia-smi

# 4. Bring results back. Only /scratch/out may be read.
amux box pull embed-1 /scratch/out --dest ./embed-1-out

# 5. End it: the server's preview, then the delete.
amux box down embed-1 --dry-run
amux box down embed-1 --why "embeddings done"
```

### Run in someone else's cluster as a named target

A cluster's owner fixes what a pod there must look like: the account it runs as, the node pool, the
tolerations, the host names it may reach, who may start it. A target holds all of it under one name,
so nobody retypes it and nobody gets one field wrong.

The config file's `targets` object maps a name to the same keys as the file's top level, plus:

| Key | Meaning |
|---|---|
| `impersonate` | the Kubernetes user that may start work there. Calls carry `kubectl --as` |
| `starters` | the amux workers that may act as that user. No list means any caller |
| `result_allow` | the `gs://` prefixes `results` may read |

`--target T` (or `AMUX_BOX_GKE_TARGET`) picks one, on every verb. A flag wins over the target, and
the target over the file's top level. `amux box targets` lists them. A box's record keeps its
target's name, so later verbs on it need no flag. A worker with no record of a box, because another
identity started it, names the target: `amux box logs NAME --target T`.

[`examples/amux-box-gke-target.json`](examples/amux-box-gke-target.json) is a whole target for an
isolated research namespace: one service account that mounts no token, one GPU pool with three
taints, no DNS (two `hostAliases` reach Cloud Storage and the metadata server), one identity that may
start pods, a gate before any change, results in one bucket prefix, and a node price. Copy it to
`~/.amux/boxes/gke.json` and put in your cluster's names.

**Who may start it.** Some clusters let one identity create pods in a namespace and refuse every
other, by an admission rule. Role-based access cannot say that alone, so `kubectl auth can-i`
answers yes for an admin the admission rule will still refuse. `up`, `down` and `reap` therefore
check both: the cluster's answer to `can-i`, and whether the caller is the identity the target
names. A worker in `starters` acts as that identity. Any other caller acts as itself and is stopped
before anything changes:

```
amux box (gke): this caller may not create Jobs in namespace research-a of gke_my-project_us-east1_my-cluster.
  you are:            ops@my-project.iam.gserviceaccount.com (amux worker research-lane)
  the target expects: team-a:starter (target research-a); workers that may act as it: team-a-lane
  kubectl auth can-i create jobs.batch: yes
The run must be started by team-a:starter. Nothing was created. Write it up for that identity with
`amux box request NAME --target T ...`: a folder holding the Job and its start command.
```

`starters` is a guard on this machine against starting somebody else's work by accident. The
boundary is the cluster's admission rule and its audit log.

**A run request.** `amux box request NAME --target T [up's flags] --out DIR` renders the Job and
writes three files. It contacts no cluster; `--check` adds reads (does the namespace exist, who is
the caller, what does `can-i` say).

- `job.json`: the exact Job.
- `request.json`: its sha256, the image and its digest, the inputs from `--input-list FILE` (one
  per line: a name and its sha256; a local file with no hash is hashed), each `--expect-output`,
  the price estimate, the start commands, and the target as it was.
- `START.md`: the same for a person, with the commands to read the log, fetch the results and see
  the node pool back at zero.

The identity that may start it runs `amux box up --provider gke --from-request DIR`. That checks the
caller, runs the gate, creates the Job in `job.json` and keeps a record. A `job.json` that no longer
matches the request's sha256 is refused.

#### Worked example: a GPU Job in an isolated research namespace

The cluster's owner has made namespace `research-a`, its quota, account `research-a-job`, pool
`research-a-gpu` (zero nodes at rest, three taints), a network policy that allows only Google's
private API range and the metadata server, and an admission rule that lets `team-a:starter` alone
start pods. The target is the example file. The worker `research-lane` prepares the run and
`team-a-lane` starts it.

```bash
# research-lane. 1. Read the Job. No cluster is called.
amux box up smoke-01 --provider gke --target research-a \
  --image us-east1-docker.pkg.dev/my-project/research/runner@sha256:<digest> \
  --args smoke --cpu 2 --memory 6Gi --ttl 25m --dry-run

# 2. Write the run request and hand the folder over.
amux box request smoke-01 --target research-a \
  --image us-east1-docker.pkg.dev/my-project/research/runner@sha256:<digest> \
  --args smoke --cpu 2 --memory 6Gi --ttl 25m \
  --input-list ./staged-files.txt \
  --expect-output gs://my-research-results/results/smoke-01 \
  --check --out ./requests/smoke-01

# team-a-lane. 3. Start exactly that Job. It runs as team-a:starter, after the gate.
amux box up --provider gke --from-request ./requests/smoke-01 --dry-run
amux box up --provider gke --from-request ./requests/smoke-01

# research-lane. 4. Watch it and read its log.
amux box ls --provider gke --target research-a
amux box logs smoke-01 --target research-a --follow

# 5. Bring back what it wrote. Only gs://my-research-results/results may be read.
amux box results smoke-01 --from gs://my-research-results/results/smoke-01 \
  --dest ./smoke-01-results --target research-a

# 6. The Job ended well and the pool is back to zero nodes.
amux box verify smoke-01 --target research-a

# team-a-lane. 7. Remove the finished Job sooner than the cluster would.
amux box down smoke-01 --why "smoke read"
```

`verify` reads the pool twice: the cluster's node list, and the size of the pool's instance groups
through `gcloud`. With no `gcloud` it says so and reports the cluster's count alone. A pool takes
some minutes to scale down after its last pod, so a first read may still show a node.
