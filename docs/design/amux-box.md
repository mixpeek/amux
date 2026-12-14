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
  pre-authorised and tagged `AMUX_BOX_TAILSCALE_TAG`, and expires with the box. The box
  joins with Tailscale SSH.

## Scope

Each box runs as its own service account, `amux-<id>`. That account holds only the
`--grant` entries:

- `bucket:<name>:read|write`: `storage.objectViewer` or `objectAdmin` on that bucket
- `registry:<location>/<repo>:read|push`: `artifactregistry.reader` or `writer` on that repository
- `role:<role>`: a project role. This is broad, so name it on purpose.

The account is deleted with the box.

## A box is this amux, without the workers

Owner decision, 2026-12-14: "Make sure amux box stuff uses the same Claude Code (with
account rotations), gemini, codex, grok etc. stuff as the local one", "i want it to just be
amux there should be no difference", and "it should be a copy of the amux server without
all the workers. Same configurations however. Make sure its the most secure connection
possible too." This replaces the earlier rule that no secret reaches a box unless the goal
brings it: a box now carries this server's provider keys and settings.

After the instance is up, `amux box up` provisions it over the box's SSH session (IAP, or
Tailscale when configured). Each step prints `verdict=box_step_ok` or
`WARN verdict=box_step_failed` and is kept on the box record:

1. **reach**: wait up to `AMUX_BOX_SSH_WAIT_S` (300) for SSH.
2. **bootstrap**: `cloud/desktop/bootstrap.sh` with `AMUX_BOX_MODE=1`, read from
   origin/main. It installs the amux server (CI image binary, systemd user unit), Node, the
   `claude`, `codex` and `gemini` CLIs (npm) and `grok` (xAI's installer, linked into
   `/usr/local/bin`), installs Claude account rotation (`AMUX_CLAUDE_ROTATE=1`), sets
   `AMUX_RS_BIND=127.0.0.1` and lets ufw admit port 22 only. Box mode skips the desktop,
   RDP, Caddy, the door, edge hardening and self-updates.
3. **config**: this server's configuration (below), then a server restart and a health
   check. When `OPENAI_API_KEY` is set here, `codex login --with-api-key` reads it from stdin.
4. **accounts**: `cloud/desktop/claude-accounts.sh` signs the box into every account the
   local rotation knows (`~/.amux/claude-usage/accounts.json` and
   `~/.amux/claude-accounts/*`), reaching the box through `SSH_CMD` (the same
   `gcloud compute ssh --tunnel-through-iap` command `amux box ssh` uses). Each account gets
   the box's own token. This Mac's Claude, Codex and Grok OAuth files are never copied:
   their refresh tokens rotate on use, so a copy can sign this Mac out.

A failed step stops the steps after it, `up` exits 5 with
`WARN verdict=box_provision_failed`, the receipt carries `host.failed_steps`, and
`amux box provision <id>` (or `--only bootstrap|config|accounts`) resumes it. A folder
already signed in is skipped, so the accounts step is safe to re-run.

### What is copied

Values go on the SSH session's stdin and land in files of mode 600 owned by the box's
`amux` user. None is ever in a command line, instance metadata or a log line.

| Copied | Why |
|---|---|
| `~/.amux/server.env`, merged into the box's own | provider keys and server settings |
| `~/.amux/amux.env`, `~/.amux/env/*.env` | global and group scope layers |
| prefs in `PREFS_ALLOW` (helper model, compaction, rate-limit and resume policy, theme, ...) | settings; the other prefs are state |
| `~/.amux/skills` | skills the server seeds into workers |
| `~/.claude/CLAUDE.md`, `commands`, `skills`, `agents` | Claude Code configuration |
| `~/.gemini/settings.json`, `GEMINI.md` | Gemini CLI settings |
| top-level `model`, `model_reasoning_effort`, `model_provider`, `personality`, `service_tier` from `~/.codex/config.toml` | Codex settings; its tables name paths on this Mac |

Not copied: worker env files (`~/.amux/sessions`), the database (board, messages,
history, schedules: a copied schedule would fire twice), per-worker rules and memories,
logs, uploads, browser profiles, mail and calendar tokens, `~/.claude/settings.json` (its
hooks name scripts on this Mac) and every OAuth login file.

`CONFIG_DENY` and `CONFIG_DENY_PATTERNS` in `scripts/amux-box.py` keep these keys here,
each with its reason in the code: this Mac's address (`AMUX_PUBLIC_URL`,
`AMUX_OAUTH_ORIGIN`, `AMUX_APPS_URL`), its tunnel, amux Cloud identity, owner alert
channels and web push identity, the calendar feed, rotating OAuth tokens (`*REFRESH_TOKEN*`,
social access tokens), production money keys (`*LIVE_SECRET*`), store keys, email
sending, another host's passwords, `CLAUDE_CODE_OAUTH_TOKEN` (rotation owns the login) and
any value that is a path on this Mac. `--include-key KEY` or `AMUX_BOX_CONFIG_INCLUDE`
copies a denied key on purpose. The box record lists what was copied and what was kept
(`config.server_env_keys`, `config.denied`).

### The connection

- No public IP, OS Login, `block-project-ssh-keys`, IAP to tcp:22 (unchanged).
- amux on the box binds 127.0.0.1:8824 only; reach the dashboard through the SSH session.
- ufw on the box admits 22 only. No Caddy, no door, no RDP. Tailscale only when configured.

`amux box verify` checks each of these as its own line: the instance's network tags are
only `AMUX_BOX_TAG`, every enabled ingress firewall rule that reaches the box admits only
35.235.240.0/20 to tcp:22 (a broader rule, such as the default network's
`default-allow-internal`, fails by name), amux answers on the box, port 8824 listens on
loopback only, and nothing but sshd listens off loopback. On a host box it also reports,
per provider, whether the CLI is installed and signed in, compared with how it is signed in
here, and how many Claude accounts are signed in against the local count. `--json` carries
these under `providers` with `measured`.

### What differs from this Mac, and why

- Codex here signs in with ChatGPT. The box uses `OPENAI_API_KEY` when it is set here, and
  is otherwise unsigned until someone runs `codex login --device-auth` on it.
- Grok signs in with its own login or `XAI_API_KEY`. Without the key here, the box's grok
  is installed but unsigned (`grok login --device-auth` on the box).
- Gemini uses the key in server.env (`GEMINI_API_KEY` or `GOOGLE_API_KEY`) and the copied
  settings; an OAuth login here is not copied.

### Opting out

`--bare` makes the old empty machine (startup script only). `--no-accounts` (or
`AMUX_BOX_CLAUDE_ACCOUNTS=0`) skips the Claude sign-ins, which need a headed browser on
this machine.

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
