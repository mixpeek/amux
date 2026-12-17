# Apple Health data in amux

Owner, 2026-12-14 (Chat tab): "figure out where the HealthKit work is across my amux env ... and
push it to continue." The search found no earlier code: the only trace was a note that morning
asking for "apple health integration via connector". This is the first build (AMUX-8650).

## Shape

It follows location history (docs/design/location-history.md) on purpose: the iPhone app is the
only thing that can read HealthKit, so it reads, buffers durably and uploads to the owner's own
server, which stores and serves.

| Piece | Where | What it does |
|---|---|---|
| Reader | `ios/AmuxApp/Sources/HealthSync.swift` | Off until the owner turns on Settings > Apple Health. Read-only. One anchored query per type: the first sync reads everything (the last 365 days of the types written all day, such as heart rate), later ones only new samples and deletions. Observer queries with hourly background delivery, plus foreground and "Sync now". Anchors advance only after the samples are in the durable buffer. |
| Shape | `ios/AmuxApp/Sources/HealthData.swift` | What is read and the upload shape: all 120 quantity types and 69 category types of the iOS 26 SDK, by name (a type this iOS lacks is skipped), plus workouts, ECG classifications and logged moods. Values go in one fixed unit per type. |
| Store | `crates/amux-server/src/api/healthkit.rs`, migration 0201 | `health_samples`, one row per HealthKit sample keyed by its UUID (a retry is a no-op); `health_deleted` keeps a sample deleted on the phone from returning. |
| Reads | `GET /api/healthkit/types`, `/samples?type=&since=&until=&limit=`, `/daily?type=&days=` | What workers use. `type` takes the short name (`StepCount`, `HeartRate`, `SleepAnalysis`, `Workout`). `/daily` sums totals, gives avg/min/max for levels, and minutes for sleep (asleep stages only) and workouts, per local day, with the sources that contributed. |

The same data is also kept as plain files (owner, 2026-12-17: "into Amux as just, like, a local
file"), by `export` in `healthkit.rs`, in `~/.amux/health/`: `<Type>.csv` with every sample,
`daily.csv` with one row per type and local day, and `index.json` with what is there. They are
written again about 3 s after an upload that changed something, and a lost or stale file is found
from `index.json` and rewritten. Log: `health_files_written`, `health_files_not_written`.

Writes (`POST /api/healthkit/samples`) need the owner's bearer, as location history does: every
worker runs on this machine, so loopback alone must not let a lane invent health data.

## The connector

Apple Health is a connector (owner, 2026-12-14: "make sure the HealthKit works with connectors"):
`apple-health` in `connectors.rs`, of a new kind, `Auth::Device`, because nothing is pasted or
granted on the server. Connect means turning on Settings > Apple Health in the iPhone app and
allowing the data kinds there; Apple Health has no cloud API. The Connectors tab card shows the
status (`needs_device` until the first upload, `stale` after two days without one), the last
upload and device, every data type with its count, and who may read.

Reads are closed by default, because health data is sensitive. The owner reads; a worker reads when
the `connectors` scope enables `apple-health` for it (global, group or worker, the same scope every
connector uses), or, while no layer names `apple-health` at all, when it is `gainz`. Anyone the
server cannot identify is refused. A refusal logs `health_read_refused`.

The files are not behind that gate. They are readable only by this Mac's owner (mode 0600, folder
0700), and every worker runs as the owner, exactly as with the same rows in `amux.db`. Refusing a
worker the folder by name would take a rule in `boundaries.toml`, which is the owner's to approve.

Events: a new workout emits `health.workout`, a new sleep record `health.sleep` (source `health`),
once per HealthKit sample, so `amux subscribe "a new workout"` wakes gainz. The event carries the
sample's id, type and times only; the values stay behind the read gate.

## Signing

The app's entitlements carry HealthKit and its background delivery. The App ID needs the HealthKit
capability before a profile can carry it; the `create_certs` lane (ios-setup-certs.yml) enables it
and re-mints the profiles. That lane is blocked while App Store Connect refuses every call for a
missing agreement (AMUX-8649), so HealthKit ships in the first TestFlight build after that.

## Test

- Server: `crates/amux-server/tests/healthkit_api.rs` (owner-only write, retry, deletion, worker reads) and unit tests in `healthkit.rs`.
- iOS: `ios/AmuxAppTests/HealthDataTests.swift` (the conversion on in-memory samples).
- Simulator e2e: `ios/test/sim-health.py --server <amux-server>` answers iOS's permission sheet, seeds made-up samples, syncs to a throwaway server, and reads them back as a worker and as files.

## Not done yet

- Health in the dashboard (a Health tab or a Map-style view). Workers read the API today.
- Clinical records (their own entitlement), ECG voltage traces, workout routes, heartbeat series, audiograms, medications, and fixed facts (birth date, blood type) are not read.
