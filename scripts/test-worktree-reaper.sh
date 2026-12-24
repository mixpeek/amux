#!/usr/bin/env bash
# scripts/worktree-reaper.py and scripts/git-hooks/post-checkout, against temp git
# repos. Every case names the verdict it expects, so a mutation of one rule reddens
# the case that names it.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REAPER="$HERE/worktree-reaper.py"
HOOK="$HERE/git-hooks/post-checkout"
T=$(mktemp -d "${TMPDIR:-/tmp}/wt-reaper-test.XXXXXX")
trap 'rm -rf "$T"' EXIT
fails=0
ok()   { printf '  ok   %s\n' "$*"; }
bad()  { printf '  FAIL %s\n' "$*"; fails=$((fails+1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want '$2', got '$3')"; fi; }
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 AMUX_SESSION=reaper-test-owner
g() { git -C "$1" "${@:2}" >/dev/null 2>&1; }
old() { python3 -c 'import os,sys,time;t=time.time()-3*3600
for p in sys.argv[1:]:
  os.path.exists(p) and os.utime(p,(t,t))' "$@"; }
gd() { git -C "$1" rev-parse --absolute-git-dir; }
age() { old "$(gd "$1")/HEAD" "$(gd "$1")/logs/HEAD"; }

git init -q --bare -b main "$T/origin.git"
git clone -q "$T/origin.git" "$T/repo" 2>/dev/null
R="$T/repo"
mkdir -p "$R/.git/hooks" && cp "$HOOK" "$R/.git/hooks/post-checkout"
echo a > "$R/f"; g "$R" add f; g "$R" commit -m base; g "$R" push -q origin HEAD:main; g "$R" fetch -q origin
W="$T/wts"; mkdir -p "$W"
mk() { git -C "$R" worktree add -q --detach "$W/$1" origin/main >/dev/null 2>&1; }

# landed: a commit that went to main by its own sha
mk landed; echo b > "$W/landed/f"; g "$W/landed" commit -am landed; g "$W/landed" push -q origin HEAD:main
# patch-equivalent: cherry-picked onto main under a new sha
mk cherry; echo c > "$W/cherry/g"; g "$W/cherry" add g; g "$W/cherry" commit -m cherry
# rewritten: same author time and subject, different content on main
mk rewritten; echo r > "$W/rewritten/h"; g "$W/rewritten" add h; g "$W/rewritten" commit -m rewritten-subject
mk unlanded; echo u > "$W/unlanded/u"; g "$W/unlanded" add u; g "$W/unlanded" commit -m "unlanded work"
mk dirty; echo d >> "$W/dirty/f"
mk inuse
mk fresh
mk freshwork; echo w > "$W/freshwork/w"; g "$W/freshwork" add w; g "$W/freshwork" commit -m "work in progress"
mk scoped
# halfgone: a removal killed part way leaves only unstaged deletions (2026-12-24)
mk halfgone; rm "$W/halfgone/f"
# staged: a staged deletion is somebody's change, not an interrupted removal
mk staged; g "$W/staged" rm -q f
g "$R" fetch -q origin
# main gets the cherry and the rewrite
g "$R" checkout -q -B tmpmain origin/main
# Another committer: picked in the same second as the original, the copy was the
# same commit, and the reaper rightly said merged.
GIT_COMMITTER_NAME=picker git -C "$R" cherry-pick "$(git -C "$W/cherry" rev-parse HEAD)" >/dev/null 2>&1
at=$(git -C "$W/rewritten" log -1 --format=%at)
echo DIFFERENT > "$R/h"; g "$R" add h; GIT_AUTHOR_DATE="@$at +0000" git -C "$R" commit -qm rewritten-subject
g "$R" push -q origin HEAD:main; g "$R" fetch -q origin; g "$R" checkout -q --detach origin/main; g "$R" branch -D tmpmain
# date every worktree 3h idle except "fresh", which stays inside the grace period
for w in landed cherry rewritten unlanded dirty inuse scoped halfgone staged; do age "$W/$w"; done

echo "[]" > "$T/sessions.json"
printf '["%s"]\n' "$(cd "$W/inuse" && pwd -P)" > "$T/cwds.json"
run() { python3 "$REAPER" --repo "$R" --sessions-json "$T/sessions.json" --cwds-json "$T/cwds.json" \
  --state "$T/state.json" --grace-h 1 --json "$T/out.json" "$@" > "$T/log.txt" 2>&1; }
v() { python3 -c 'import json,os,sys
d={os.path.basename(r["path"]):r for r in json.load(open(sys.argv[1]))}
print(d.get(sys.argv[2],{}).get(sys.argv[3] if len(sys.argv)>3 else "verdict","absent"))' "$T/out.json" "$@"; }

echo "[1] post-checkout records the creator in the worktree's admin dir"
check "marker names AMUX_SESSION" "session=reaper-test-owner" "$(grep '^session=' "$(gd "$W/landed")/amux-owner" 2>/dev/null)"
check "marker is outside the work tree (status clean)" "" "$(git -C "$W/landed" status --porcelain)"
(cd "$R" && sh .git/hooks/post-checkout 0000000000000000000000000000000000000000 x 1)
check "main checkout gets no marker" "no" "$([ -e "$R/.git/amux-owner" ] && echo yes || echo no)"
mk plain; rm -f "$(gd "$W/plain")/amux-owner"; g "$W/plain" checkout -q --detach HEAD
check "an ordinary checkout writes no marker" "no" "$([ -e "$(gd "$W/plain")/amux-owner" ] && echo yes || echo no)"
git -C "$R" worktree remove "$W/plain" >/dev/null 2>&1

echo "[2] dry run judges every worktree and removes nothing"
run
check "landed -> would_remove" would_remove "$(v landed)"
check "owner attributed from the marker" marker "$(v landed owner_source)"
check "cherry-picked -> would_remove" would_remove "$(v cherry)"
check "cherry landed as patch_equivalent" patch_equivalent "$(v cherry landed)"
check "replayed under new content -> would_remove" would_remove "$(v rewritten)"
check "replay detected as rewritten" rewritten "$(v rewritten landed)"
check "an interrupted removal -> would_remove" would_remove "$(v halfgone)"
check "and it is named as one" 1 "$(v halfgone half_removed)"
check "a staged deletion is not one" handoff_dirty "$(v staged)"
check "unlanded, owner gone -> handoff_unlanded" handoff_unlanded "$(v unlanded)"
check "dirty tracked file, owner gone -> handoff_dirty" handoff_dirty "$(v dirty)"
check "process cwd inside -> keep_in_use" keep_in_use "$(v inuse)"
check "touched inside the grace period -> keep_active" keep_active "$(v fresh)"
check "unlanded, owner gone, but HEAD moved minutes ago -> keep_unlanded" keep_unlanded "$(v freshwork)"
check "the repo's own checkout -> skip_shared_checkout" skip_shared_checkout "$(v repo)"
check "dry run removed nothing" "yes" "$([ -d "$W/landed" ] && echo yes)"
check "summary says owners measured" "1" "$(grep -c 'summary measured=yes mode=dry_run.*owners=measured in_use_probe=measured' "$T/log.txt")"

echo "[3] a live owner keeps its unlanded work without a handoff"
echo '[{"name":"reaper-test-owner","running":true,"archived":false}]' > "$T/sessions.json"
run
check "unlanded, owner running -> keep_unlanded" keep_unlanded "$(v unlanded)"
check "landed but owner running and idle 3h < 24h -> keep_active" keep_active "$(v landed)"
echo "[]" > "$T/sessions.json"

echo "[4] owners unmeasured: no handoff is claimed"
python3 "$REAPER" --repo "$R" --sessions-json "$T/nope.json" --cwds-json "$T/cwds.json" --state "$T/state.json" \
  --grace-h 1 --json "$T/out.json" > "$T/log.txt" 2>&1
check "unlanded with owners unmeasured -> keep_unlanded" keep_unlanded "$(v unlanded)"
check "summary says owners UNMEASURED" "1" "$(grep -c 'owners=UNMEASURED' "$T/log.txt")"

echo "[5] --only-under limits removal to one prefix"
run --apply --only-under "$W/scoped"
check "inside the prefix -> removed" removed "$(v scoped)"
check "outside the prefix -> would_remove_outside_scope" would_remove_outside_scope "$(v landed)"
check "scoped dir gone" "no" "$([ -d "$W/scoped" ] && echo yes || echo no)"

echo "[6] apply removes the safe class only"
run --apply
for w in landed cherry rewritten halfgone; do check "$w removed" removed "$(v $w)"; check "$w dir gone" no "$([ -d "$W/$w" ] && echo yes || echo no)"; done
check "rewritten commit kept under refs/amux/retired" "1" "$(git -C "$R" for-each-ref refs/amux/retired | grep -c rewritten)"
for w in unlanded dirty inuse fresh; do check "$w kept on disk" yes "$([ -d "$W/$w" ] && echo yes || echo no)"; done
check "unlanded commit still reachable" "1" "$(git -C "$W/unlanded" log --oneline -1 | grep -c 'unlanded work')"
check "shared checkout untouched" yes "$([ -f "$R/f" ] && echo yes)"

echo "[7] a landed branch worktree is removed and its branch kept"
git -C "$R" worktree add -q -b feat "$W/branchwt" origin/main >/dev/null 2>&1; age "$W/branchwt"
run --apply
check "branch worktree removed" removed "$(v branchwt)"
check "branch survives" "1" "$(git -C "$R" branch --list feat | grep -c feat)"

echo "[8] --max-remove bounds a run; the rest wait for the next one"
for w in cap1 cap2; do mk $w; age "$W/$w"; done
run --apply --max-remove 1
check "one removed under the cap" "1" "$(grep -c 'verdict=removed ' "$T/log.txt")"
check "the other deferred" "1" "$(grep -c 'verdict=remove_deferred ' "$T/log.txt")"
run --apply
check "the deferred one goes on the next run" "1" "$(grep -c 'verdict=removed ' "$T/log.txt")"

echo
if [ "$fails" = 0 ]; then echo "worktree-reaper suite: PASS"; else echo "worktree-reaper suite: FAIL ($fails)"; exit 1; fi
