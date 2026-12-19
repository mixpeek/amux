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
mxp-tubescience's request for one secret and one repository).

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
- **Cap check.** `AMUX_BOX_CAP_CHECK` is a shell command. It runs before anything is made,
  with `AMUX_BOX_OWNER` and `AMUX_BOX_USD_DAY` in its environment. A non-zero exit refuses
  the box (exit 3, `verdict=box_refused_over_cap`). Unset, `up` says
  `verdict=box_cap_unchecked`.

## Settings

| Name | Default | |
|---|---|---|
| `AMUX_BOX_PROJECT` | (required) | GCP project |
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
- **Price.** `AMUX_BOX_MODAL_RATES=<cpu core-hour>,<GiB-hour>[,<GPU-hour>]`; unmeasured without it.
- **Python.** `AMUX_BOX_MODAL_PYTHON` names the Python with the Modal SDK; by default the
  `uv tool install modal` environment (run as x86_64 on an Apple-silicon Mac whose wheels are).
