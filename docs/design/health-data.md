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
| Reader | `ios/AmuxApp/Sources/HealthSync.swift` | Off until the owner turns on Settings > Apple Health. Read-only. One anchored query per type: the first sync reads the last 365 days, later ones only new samples and deletions. Observer queries with hourly background delivery, plus foreground and "Sync now". Anchors advance only after the samples are in the durable buffer. |
| Shape | `ios/AmuxApp/Sources/HealthData.swift` | What is read (steps, distance, flights, energy, exercise time, heart rate and resting/walking average, HRV, VO2 max, SpO2, respiratory rate, weight, body fat, lean mass, BMI, nutrition, water, sleep, mindful minutes, workouts) and the upload shape. Values go in one fixed unit per type. |
| Store | `crates/amux-server/src/api/healthkit.rs`, migration 0201 | `health_samples`, one row per HealthKit sample keyed by its UUID (a retry is a no-op); `health_deleted` keeps a sample deleted on the phone from returning. |
| Reads | `GET /api/healthkit/types`, `/samples?type=&since=&until=&limit=`, `/daily?type=&days=` | What workers use. `type` takes the short name (`StepCount`, `HeartRate`, `SleepAnalysis`, `Workout`). `/daily` sums totals, gives avg/min/max for levels, and minutes for sleep (asleep stages only) and workouts, per local day, with the sources that contributed. |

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
- Simulator e2e: a Debug simulator build's `SimTestHarness` takes `health.json` commands (`enable`, `seed`, `sync`, `status`). The test seeds steps and a heart rate into the simulator's Health store, syncs to a throwaway amux server, and reads them back from `/api/healthkit`.

## Not done yet

- Health in the dashboard (a Health tab or a Map-style view). Workers read the API today.
- Clinical records and ECG are not read.
