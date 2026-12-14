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

The account is deleted with the box. No secret reaches the box unless the goal brings it.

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
grants, every ending and the receipts).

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
