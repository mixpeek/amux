# Worker lifecycle hooks

amux does not decide what happens to your files when a worker goes away. It
reclaims only the worktree it cut itself (`CC_WORKTREE=1`). Any folder you
pointed a worker at stays where it is: your own worktree, a build cache, a
simulator. If you want a cleanup step, you attach your own command to the
worker's lifecycle with two pieces amux already has: events and shell
schedules.

## On delete: `worker.deleted`

Every worker delete records a `worker.deleted` event: the dashboard's Delete,
`POST /api/sessions/<name>/delete`, and `DELETE /api/workers/<id>`. A shell
schedule with `trigger_on: worker.deleted` runs once per deleted worker. Its
command gets the event as JSON in `AMUX_EVENT` (and `worker.deleted` in
`AMUX_EVENT_TYPE`).

| field | meaning |
|---|---|
| `worker`, `session` | the deleted worker's name |
| `dir` | the folder it worked in (`CC_DIR`) |
| `dir_exists` | whether that folder is still there after amux's own reclaim |
| `toplevel`, `repo`, `branch` | the git work tree, the repo it belongs to, the branch checked out (empty when HEAD is detached) |
| `linked_worktree` | `dir` is a `git worktree`, not the repo's main checkout |
| `git_measured`, `git_why_unmeasured` | whether the git probe ran. An empty `repo` with `git_measured: false` means amux could not look, not that the folder has no repo |
| `amux_worktree`, `amux_worktree_reclaimed` | the worktree amux cut for the worker and whether amux removed it (`null` when there was none) |
| `via` | `sessions` or `workers`: which delete path recorded the event |
| `deleted_at`, `key` | when the delete happened, and a key unique to this delete |

amux reads the git facts before it removes anything. After the delete, the env
file that named the folder is gone.

### Scope

- **Every worker:** leave `trigger_sessions` empty.
- **Some workers:** set `trigger_sessions` to comma-separated globs
  (`sim-*,ios-*`).
- **Only some deletes:** set `trigger_filter`, for example
  `{"field": "linked_worktree", "op": "eq", "value": true}`.

Create the hook schedule without a `session`, or on a worker you keep. Deleting
a worker also deletes that worker's own schedules, and a hook stored on the
worker being deleted would go with it.

### How it runs

- **Asynchronous.** The delete answers first, without waiting for your
  command. The event dispatcher starts the run on its next pass. A slow or
  failing script cannot hold up or undo a delete.
- **One run per delete.** Deleting two workers back to back runs the command
  twice, and the two runs can overlap. If yours must not overlap, serialize
  inside the script (`flock`).
- **Timeout and failures.** These are the same as any shell schedule: the
  shell timeout (600s by default), the run in the schedule's Runs history with
  source `event:worker.deleted`, and the scheduler's failure notices.
- **Restarts.** The event is stored before the run, and the dispatcher keeps
  its place across a server restart. A hook that had not run yet still runs
  after the restart.

### Example: remove the worker's own worktree when it is safe

```bash
#!/bin/bash
# Owner's hook: trigger_on=worker.deleted, kind=shell.
# Removes the deleted worker's folder only if it is a clean linked worktree
# with nothing unpushed, plus the Xcode DerivedData built from it. Never forced.
set -euo pipefail
ev=${AMUX_EVENT:?}
get() { python3 -c 'import json,os,sys; print(json.loads(os.environ["AMUX_EVENT"]).get(sys.argv[1]) or "")' "$1"; }
dir=$(get toplevel); repo=$(get repo)
[ "$(get linked_worktree)" = "True" ] && [ -d "$dir" ] && [ -n "$repo" ] || exit 0
[ -z "$(git -C "$dir" status --porcelain)" ] || { echo "dirty: $dir kept"; exit 0; }
[ "$(git -C "$dir" rev-list --count HEAD --not --remotes)" = 0 ] || { echo "unpushed: $dir kept"; exit 0; }
git -C "$repo" worktree remove "$dir"
for d in ~/Library/Developer/Xcode/DerivedData/*/; do
  p=$(plutil -extract WorkspacePath raw "$d/info.plist" 2>/dev/null || true)
  [[ -n $p && $p == "$dir"/* ]] && rm -rf "$d"
done
echo "removed $dir"
```

Create it:

```bash
curl -s -X POST "$AMUX_URL/api/schedules" -H 'Content-Type: application/json' -d '{
  "title": "remove a deleted worker'"'"'s worktree",
  "kind": "shell",
  "command": "~/.amux/hooks/on-worker-deleted.sh",
  "trigger_on": "worker.deleted"
}'
```

The Scheduler modal in the dashboard sets the same fields.

## On a schedule

A sweep that runs on a timer is a plain recurring shell schedule, with nothing
specific to workers. A script that removes every stale, clean, fully pushed
worktree across your repos fits there as it is.

## Watching it

- `amux events ls` lists `worker.deleted` with its fields.
- `amux events tail 'worker.*'` shows each delete as it is recorded.
- The schedule's Runs show every hook run, its exit status and its output.
- The server logs `verdict=worker_deleted_event_emitted` for each delete, and
  `verdict=schedule_event_run_overlaps` when a hook run starts while another
  run of the same schedule is still going.
