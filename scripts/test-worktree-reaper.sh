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
# Never this machine's queues, trash or state, and no server.
export AMUX_HOME="$T/amux" CC_HOME="$T/amux"; mkdir -p "$T/amux/locks"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 AMUX_SESSION=reaper-test-owner
g() { git -C "$1" "${@:2}" >/dev/null 2>&1; }
old() { python3 -c 'import os,sys,time;t=time.time()-3*3600
for p in sys.argv[1:]:
  os.path.exists(p) and os.utime(p,(t,t))' "$@"; }
gd() { git -C "$1" rev-parse --absolute-git-dir; }
# The last entry of the HEAD log carries the time, so its own stamp is moved back too.
relog() { python3 -c 'import re,sys,time
p=sys.argv[1]; t=int(time.time())-3*3600
s=open(p).read(); open(p,"w").write(re.sub(r"(> )\d+( [+-]\d{4}\t?)", lambda m: m[1]+str(t)+m[2], s))' "$1" 2>/dev/null || true; }
age() { relog "$(gd "$1")/logs/HEAD"; old "$(gd "$1")/HEAD" "$(gd "$1")/COMMIT_EDITMSG" "$1"; }

git init -q --bare -b main "$T/origin.git"
git clone -q "$T/origin.git" "$T/repo" 2>/dev/null
R="$T/repo"
mkdir -p "$R/.git/hooks" && cp "$HOOK" "$R/.git/hooks/post-checkout"
echo a > "$R/f"; g "$R" add f; g "$R" commit -m base; g "$R" push -q origin HEAD:main; g "$R" fetch -q origin
W="$T/amux/work/wts"; mkdir -p "$W"   # a folder amux manages: nothing is removed from any other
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
echo '{"mode":"apply","idle_days":3}' > "$T/settings.json"
echo '{"items":[]}' > "$T/lands.json"
printf '["%s"]\n' "$(cd "$W/inuse" && pwd -P)" > "$T/cwds.json"
run() { python3 "$REAPER" --repo "$R" --sessions-json "$T/sessions.json" --cwds-json "$T/cwds.json" \
  --settings-json "$T/settings.json" --lands-json "$T/lands.json" --state "$T/state.json" --grace-h 1 --json "$T/out.json" "$@" > "$T/log.txt" 2>&1 || { [ $? = 9 ] || grep -E 'remove_failed|Error|Traceback' "$T/log.txt" | head -5 | sed 's/^/  note: exit 1: /'; }; }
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
  --settings-json "$T/settings.json" --lands-json "$T/lands.json" \
  --grace-h 1 --json "$T/out.json" > "$T/log.txt" 2>&1
check "unlanded with owners unmeasured -> keep_unlanded" keep_unlanded "$(v unlanded)"
check "landed, with owners unmeasured, is kept" keep_active "$(v landed)"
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

# ---- the owner's rules, 2026-12-25 (MSG-166849). Each case is one way to lose work.
new() { mk "$1"; age "$W/$1"; }          # landed, clean, its worker gone, 3h unused
kept() { check "$1 is still on disk" yes "$([ -d "$W/$1" ] && echo yes || echo no)"; }
setting() { printf '%s\n' "$1" > "$T/settings.json"; }

echo "[9] an unattended --apply does what AMUX_WORKTREE_CLEAN says"
new gate1
setting '{"mode":"dry_run"}'; run --apply
check "dry_run: reported only" would_remove "$(v gate1)"; kept gate1
check "and says why" 1 "$(grep -c 'verdict=dry_run_by_setting' "$T/log.txt")"
check "no hand-over flag for the cleanup tick" no "$([ -e "$T/worktree-clean.applying" ] && [ "$(find "$T/worktree-clean.applying" -newer "$T/settings.json")" ] && echo yes || echo no)"
setting '{"mode":"off"}'; run --apply
check "off: judges nothing" 1 "$(grep -c 'verdict=off' "$T/log.txt")"; kept gate1
rm -f "$T/settings.json"; run --apply
check "settings unreadable: kept" keep_unmeasured "$(v gate1)"; kept gate1
setting '{"mode":"dry_run"}'
python3 "$REAPER" clean --apply --repo "$R" --sessions-json "$T/sessions.json" --cwds-json "$T/cwds.json" --settings-json "$T/settings.json" \
  --lands-json "$T/lands.json" --state "$T/state.json" --grace-h 1 --json "$T/out.json" > "$T/log.txt" 2>&1
check "clean --apply typed on purpose removes" removed "$(v gate1)"
setting '{"mode":"apply","idle_days":3}'

echo "[10] files git does not track"
new untr; echo x > "$W/untr/notes.md"; age "$W/untr"
new built; mkdir -p "$W/built/target/debug" "$W/built/node_modules/a"; echo x > "$W/built/target/debug/bin"; echo x > "$W/built/node_modules/a/i.js"
age "$W/built"; old "$W/built/target" "$W/built/target/debug"
printf 'secret.env\ncopy.env\nbuild/\n' > "$R/.git/info/exclude"; echo same > "$R/copy.env"
new ign; echo k > "$W/ign/secret.env"; age "$W/ign"
new igncopy; echo same > "$W/igncopy/copy.env"; age "$W/igncopy"
new ignrepo; git init -q "$W/ignrepo/build"; age "$W/ignrepo"
run --apply
check "an untracked file -> keep_untracked" keep_untracked "$(v untr)"; kept untr
check "target and node_modules do not hold it" removed "$(v built)"
check "an ignored file of its own -> keep_untracked" keep_untracked "$(v ign)"; kept ign
check "an ignored copy of the main checkout's file does not hold it" removed "$(v igncopy)"
check "a repository inside an ignored build folder -> keep_untracked" keep_untracked "$(v ignrepo)"; kept ignrepo
: > "$R/.git/info/exclude"; rm -f "$R/copy.env"
new newdir; mkdir "$W/newdir/build"; echo x > "$W/newdir/build/main.c"; age "$W/newdir"; run --apply
check "an untracked build/ git does not ignore may be source -> keep_untracked" keep_untracked "$(v newdir)"; kept newdir

echo "[11] edits git status does not show"
new hid; g "$W/hid" update-index --assume-unchanged f; echo hidden >> "$W/hid/f"; age "$W/hid"
new skipwt; g "$W/skipwt" update-index --skip-worktree f; age "$W/skipwt"
run --apply
check "an assume-unchanged edit -> keep_dirty" keep_dirty "$(v hid)"; kept hid
check "a flag with no edit does not hold it" removed "$(v skipwt)"
new onedel; echo z > "$W/onedel/z"; g "$W/onedel" add z; g "$W/onedel" commit -m z; g "$W/onedel" push -q origin HEAD:main; g "$R" fetch -q origin
rm "$W/onedel/z"; age "$W/onedel"; run --apply
check "one deleted file is an edit, not half a removal" handoff_dirty "$(v onedel)"; kept onedel

echo "[12] a process, a land or a gate that names it"
new proc; new argv; new ticket; new served; new ownerland
sh -c "cd '$W/proc' && exec sleep 300" & P1=$!
python3 -c 'import time; time.sleep(300)' "$W/argv/f" & P2=$!
new argv-longer
trap 'kill $P1 $P2 2>/dev/null || true; rm -rf "$T"' EXIT
sleep 1
live() { python3 "$REAPER" --repo "$R" --sessions-json "$T/sessions.json" --settings-json "$T/settings.json" --lands-json "$T/lands.json" \
  --state "$T/state.json" --grace-h 1 --json "$T/out.json" "$@" > "$T/log.txt" 2>&1; }
live
check "a real process working in it -> keep_in_use" keep_in_use "$(v proc)"
check "a real command line naming it -> keep_in_use" keep_in_use "$(v argv)"
check "a longer name is not the same path" would_remove "$(v argv-longer)"
kill $P1 $P2 2>/dev/null; wait $P1 $P2 2>/dev/null || true
echo q > "$W/ticket/q"; g "$W/ticket" add q; g "$W/ticket" commit -m q; g "$W/ticket" push -q origin HEAD:main; g "$R" fetch -q origin; age "$W/ticket"
mkdir -p "$T/amux/locks/land-abc.q"
printf 'someone\n%s\n%s\n1\n' "$(git -C "$W/ticket" rev-parse HEAD)" "$R/.git" > "$T/amux/locks/land-abc.q/001-1"
run
check "an amux land ticket for its commit -> keep_land" keep_land "$(v ticket)"
rm -f "$T/amux/locks/land-abc.q/001-1"
printf 'reaper-test-owner\n%s\n%s\n1\n' 1111111111111111111111111111111111111111 "$R/.git" > "$T/amux/locks/land-abc.q/002-1"
run
check "a ticket of its worker in this repository -> keep_land" keep_land "$(v ownerland)"
rm -f "$T/amux/locks/land-abc.q/002-1"
echo "{\"items\":[{\"state\":\"queued\",\"lane\":\"x\",\"sha\":\"$(git -C "$W/ticket" rev-parse HEAD)\",\"repo\":\"$R/.git\"}]}" > "$T/lands.json"; run
check "the server's land queue names its commit -> keep_land" keep_land "$(v ticket)"
echo '{"error":"x"}' > "$T/lands.json"; run --apply
check "a land queue that cannot be read -> keep_unmeasured" keep_unmeasured "$(v served)"; kept served
echo '{"items":[]}' > "$T/lands.json"
mkdir -p "$T/amux/tmp/land-gate"; git -C "$R" worktree add -q --detach "$T/amux/tmp/land-gate/tree" origin/main >/dev/null 2>&1; age "$T/amux/tmp/land-gate/tree"
python3 -c 'import fcntl,sys,time
f=open(sys.argv[1],"w"); fcntl.flock(f,fcntl.LOCK_EX); time.sleep(300)' "$T/amux/tmp/land-gate/tree.lock" & P3=$!
sleep 1; run
check "a gate tree whose lock is held is kept" yes "$(v tree | grep -qE 'keep_land|keep_in_use' && echo yes || echo no)"
kill $P3; wait $P3 2>/dev/null || true; run
check "and is removable once the gate lets go" would_remove "$(v tree)"

echo "[13] who used it, and when"
new worker3h
echo '[{"name":"reaper-test-owner","running":false,"archived":true}]' > "$T/sessions.json"; run
check "archived worker, past the grace -> would_remove" would_remove "$(v worker3h)"
echo '[{"name":"reaper-test-owner","running":false,"archived":false}]' > "$T/sessions.json"; run
check "live worker, 3h unused -> keep_active" keep_active "$(v worker3h)"
setting '{"mode":"apply","idle_days":3,"per_worker":{"reaper-test-owner":0.1}}'; run
check "that worker's own setting of 0.1 day -> would_remove" would_remove "$(v worker3h)"
setting '{"mode":"apply","per_worker":{}}'; run
check "a limit nobody set is left out, and the script's own default applies" keep_active "$(v worker3h)"
setting '{"mode":"apply","idle_days":3}'
echo "[]" > "$T/sessions.json"
printf 'cwd=/x\n' > "$(gd "$W/worker3h")/amux-owner"; run
check "nobody recorded: not the same as gone, waits the full 3 days" keep_active "$(v worker3h)"
rm -f "$(gd "$W/worker3h")/amux-owner"; printf 'session=reaper-test-owner\n' > "$(gd "$W/worker3h")/amux-owner"
touch "$(gd "$W/worker3h")/logs/HEAD"; run
check "git gc rewriting its HEAD log is not use" would_remove "$(v worker3h)"
touch "$(gd "$W/worker3h")/index.lock"; run
check "a git command holding the index -> keep_in_progress" keep_in_progress "$(v worker3h)"
touch -t 202001010000 "$(gd "$W/worker3h")/index.lock"; run
check "a lock left by a killed git does not hold it for ever" would_remove "$(v worker3h)"
touch "$W/worker3h/.amux-keep"; run
check ".amux-keep -> keep_locked" keep_locked "$(v worker3h)"
rm "$W/worker3h/.amux-keep"; mkdir -p "$(gd "$W/worker3h")/rebase-merge"; run
check "a rebase part way through -> keep_in_progress" keep_in_progress "$(v worker3h)"

echo "[14] state that cannot be read, a main checkout, a clone, a symlink"
new broken; echo garbage > "$(gd "$W/broken")/index"; age "$W/broken"
new nogit; echo nonsense > "$W/nogit/.git"
ln -s "$W" "$T/link"; git -C "$R" worktree add -q --detach "$T/link/viasym" origin/main >/dev/null 2>&1; age "$W/viasym"
printf '["%s"]\n' "$W/viasym" > "$T/cwds.json"
run --apply --never "$T/link/served"
check "a corrupt index -> keep_unmeasured" keep_unmeasured "$(v broken)"; kept broken
check "an unreadable .git file -> keep_unmeasured" keep_unmeasured "$(v nogit)"; kept nogit
check "in use through its real path -> keep_in_use" keep_in_use "$(v viasym)"; kept viasym
check "--never through a symlink still protects it" skip_shared_checkout "$(v served)"; kept served
check "the main checkout" skip_shared_checkout "$(v repo)"
echo '[]' > "$T/cwds.json"
mkdir -p "$T/amux/tmp/lane"; git clone -q "$T/origin.git" "$T/amux/tmp/lane/aclone" 2>/dev/null
run --apply --clones
check "a worktree reached by a symlink is removable once unused" removed "$(v viasym)"
check "a full clone -> keep_clone" keep_clone "$(v aclone)"
check "the clone is still there" yes "$([ -d "$T/amux/tmp/lane/aclone/.git" ] && echo yes)"

echo "[15] a merge with its own edits is not on main"
mk evil; echo 1 > "$W/evil/m"; g "$W/evil" add m; g "$W/evil" commit -m evil-side; SIDE=$(git -C "$W/evil" rev-parse HEAD)
g "$W/evil" push -q origin "$SIDE:refs/heads/side"; g "$W/evil" checkout -q --detach origin/main
git -C "$W/evil" merge -q --no-commit "$SIDE" >/dev/null 2>&1; echo resolved-by-hand > "$W/evil/m"; g "$W/evil" add m; g "$W/evil" commit -m evil-merge
g "$R" checkout -q -B tmpmain origin/main; GIT_COMMITTER_NAME=picker git -C "$R" cherry-pick "$SIDE" >/dev/null 2>&1
g "$R" push -q origin HEAD:main; g "$R" fetch -q origin; g "$R" checkout -q --detach origin/main; g "$R" branch -D tmpmain
age "$W/evil"; run --apply
check "its side commit landed, its merge edit did not -> handoff_unlanded" handoff_unlanded "$(v evil)"; kept evil

echo "[16] the landed answer is kept, and only new main is compared"
mk later; echo l > "$W/later/l"; g "$W/later" add l; g "$W/later" commit -m later; age "$W/later"; run
check "not on main yet" handoff_unlanded "$(v later)"
g "$R" checkout -q -B tmpmain origin/main; GIT_COMMITTER_NAME=picker git -C "$R" cherry-pick "$(git -C "$W/later" rev-parse HEAD)" >/dev/null 2>&1
echo more > "$R/more"; g "$R" add more; g "$R" commit -m more; g "$R" push -q origin HEAD:main; g "$R" fetch -q origin
g "$R" checkout -q --detach origin/main; g "$R" branch -D tmpmain; run
check "landed after a rebase, seen on the next run" would_remove "$(v later)"
check "by patch-id" patch_equivalent "$(v later landed)"

echo "[16b] a binary file is compared by its bytes, never by its name"
mk bin; printf 'a\0one' > "$W/bin/b.dat"; g "$W/bin" add b.dat; g "$W/bin" commit -m "bin one"; age "$W/bin"
g "$R" checkout -q -B tmpmain origin/main; printf 'a\0two' > "$R/b.dat"; g "$R" add b.dat; g "$R" commit -m "bin two"
g "$R" push -q origin HEAD:main; g "$R" fetch -q origin; g "$R" checkout -q --detach origin/main; g "$R" branch -D tmpmain; run
check "other bytes on main -> not landed" handoff_unlanded "$(v bin)"

echo "[17] saved commits: written, listed, restored"
HEAD_LATER=$(git -C "$W/later" rev-parse HEAD)
mk away; echo a1 > "$W/away/a1"; g "$W/away" add a1; g "$W/away" commit -m "left behind"; AWAY=$(git -C "$W/away" rev-parse HEAD)
g "$W/away" checkout -q --detach origin/main; age "$W/away"
# What a rebase left in ORIG_HEAD, with the log gone; and the same in a checkout whose folder is gone.
mk orig; echo o1 > "$W/orig/o1"; g "$W/orig" add o1; g "$W/orig" commit -m "before a rebase"; ORIG=$(git -C "$W/orig" rev-parse HEAD)
g "$W/orig" reset -q --hard origin/main; : > "$(gd "$W/orig")/logs/HEAD"; age "$W/orig"
mk goneorig; echo o2 > "$W/goneorig/o2"; g "$W/goneorig" add o2; g "$W/goneorig" commit -m "before another"; ORIG2=$(git -C "$W/goneorig" rev-parse HEAD)
g "$W/goneorig" reset -q --hard origin/main; : > "$(gd "$W/goneorig")/logs/HEAD"; rm -rf "${W:?}/goneorig"
run --apply
check "later removed" removed "$(v later)"
check "its own commit is under refs/amux/retired" "$HEAD_LATER" "$(git -C "$R" rev-parse "refs/amux/retired/later-${HEAD_LATER:0:9}" 2>/dev/null)"
check "a commit only its HEAD log named is saved too" "$AWAY" "$(git -C "$R" rev-parse "refs/amux/retired/away-${AWAY:0:9}" 2>/dev/null)"
check "a commit only ORIG_HEAD named is saved too" "$ORIG" "$(git -C "$R" rev-parse "refs/amux/retired/orig-${ORIG:0:9}" 2>/dev/null)"
check "and from a checkout whose folder is gone" "$ORIG2 0" "$(git -C "$R" rev-parse "refs/amux/retired/goneorig-${ORIG2:0:9}" 2>/dev/null) $(git -C "$R" worktree list | grep -c goneorig)"
python3 "$REAPER" saved --repo "$R" --state "$T/state.json" > "$T/saved.txt"
check "saved lists it" 1 "$(grep -c "^away-${AWAY:0:9} .*left behind" "$T/saved.txt")"
python3 "$REAPER" restore "away-${AWAY:0:9}" --repo "$R" --to "$T/back" > "$T/restore.txt"
check "restore checks the commit out" "$AWAY" "$(git -C "$T/back" rev-parse HEAD 2>/dev/null)"
check "with its file" a1 "$(cat "$T/back/a1" 2>/dev/null)"
check "restore refuses a folder that exists" 1 "$(python3 "$REAPER" restore "away-${AWAY:0:9}" --repo "$R" --to "$T/back" | grep -c 'exists already')"
check "restore of an unknown name fails" 1 "$(python3 "$REAPER" restore nope --repo "$R" >/dev/null; echo $?)"
new refsfail; echo n > "$W/refsfail/n"; g "$W/refsfail" add n; g "$W/refsfail" commit -m refsfail
g "$R" checkout -q -B tmpmain origin/main; GIT_COMMITTER_NAME=picker git -C "$R" cherry-pick "$(git -C "$W/refsfail" rev-parse HEAD)" >/dev/null 2>&1
g "$R" push -q origin HEAD:main; g "$R" fetch -q origin; g "$R" checkout -q --detach origin/main; g "$R" branch -D tmpmain; age "$W/refsfail"
mkdir -p "$R/.git/refs/amux/retired"; touch "$R/.git/refs/amux/retired/refsfail-$(git -C "$W/refsfail" rev-parse HEAD | cut -c1-9).lock"
run --apply
check "a ref that cannot be written stops the removal" remove_failed "$(v refsfail)"; kept refsfail

echo "[18] reused while it is being judged"
new reused; new raced; new racedcommit
AMUX_REAPER_TEST_BEFORE_MOVE='case "$1" in */reused) echo new > "$1/work.txt";; esac' run --apply --only-under "$W/reused"
check "a file written before the move -> kept" keep_changed "$(v reused)"; kept reused
check "with the file" new "$(cat "$W/reused/work.txt" 2>/dev/null)"
AMUX_REAPER_TEST_MOVED='echo late > "$2/late.txt"' run --apply --only-under "$W/raced"
check "a file written as it moved -> moved back" keep_changed "$(v raced)"; kept raced
check "with the file" late "$(cat "$W/raced/late.txt" 2>/dev/null)"
check "and git still knows it" "" "$(git -C "$W/raced" status --porcelain --untracked-files=no 2>&1)"
AMUX_REAPER_TEST_MOVED='cd "$2" && echo c > c && git add c && git commit -qm raced' run --apply --only-under "$W/racedcommit"
check "a commit made as it moved -> moved back" keep_changed "$(v racedcommit)"; kept racedcommit
check "with the commit" raced "$(git -C "$W/racedcommit" log -1 --format=%s)"

echo "[19] a run that dies half way"
new crash1; new crash2
AMUX_REAPER_TEST_CRASH_AT=moved run --apply --only-under "$W/crash1"
check "died after the move: the folder is not in place" no "$([ -d "$W/crash1" ] && echo yes || echo no)"
setting '{"mode":"dry_run"}'; run
check "a dry run only reports it" 1 "$(grep -c 'verdict=interrupted_pending' "$T/log.txt")"
setting '{"mode":"apply","idle_days":3}'; run --apply --only-under "$T/nowhere"
check "the next run puts it back" 1 "$(grep -c 'verdict=interrupted_moved_back' "$T/log.txt")"; kept crash1
check "whole" "" "$(git -C "$W/crash1" status --porcelain 2>&1)"
AMUX_REAPER_TEST_CRASH_AT=verified run --apply --only-under "$W/crash2" || true
HELD=$(ls -d "$T/amux/worktree-trash"/crash2.*[0-9]); rm -f "$HELD/.git" "$HELD/f"
run --apply --only-under "$T/nowhere"
check "died while deleting: the next run finishes" 1 "$(grep -c 'verdict=interrupted_finished' "$T/log.txt")"
check "nothing left in the trash" "" "$(ls "$T/amux/worktree-trash")"
check "nor in git's list" 0 "$(git -C "$R" worktree list | grep -c crash2 || true)"
check "it is in the history" 1 "$(python3 -c 'import json,sys;print(sum(h["path"].endswith("/crash2") for h in json.load(open(sys.argv[1]))["history"]))' "$T/state.json")"

echo "[20] a folder that is already gone"
mk vanished; echo v > "$W/vanished/v"; g "$W/vanished" add v; g "$W/vanished" commit -m vanished; VAN=$(git -C "$W/vanished" rev-parse HEAD)
rm -rf "${W:?}/vanished"; run --apply
check "its unlanded commit is saved before git's record goes" "$VAN" "$(git -C "$R" rev-parse "refs/amux/retired/vanished-${VAN:0:9}" 2>/dev/null)"
check "git's record is gone" 0 "$(git -C "$R" worktree list | grep -c vanished || true)"

echo "[21] the report and one run at a time"
run --size-budget-s 60
check "the list prints a total" 1 "$(python3 "$REAPER" list --state "$T/state.json" | grep -c 'Can be removed now:')"
check "sizes and reasons are in the report" yes "$(python3 -c 'import json,sys
d=json.load(open(sys.argv[1])); t=d["totals"]; print("yes" if t["count"]==len(d["entries"]) and t["sized"]>0 and all(b["why"] for b in t["by_verdict"].values()) else t)' "$T/state.json")"
python3 -c 'import fcntl,sys,time
f=open(sys.argv[1],"w"); fcntl.flock(f,fcntl.LOCK_EX); time.sleep(300)' "$T/state.json.lock" & P4=$!
sleep 1; run --apply
check "a second run at the same time does nothing" 1 "$(grep -c 'verdict=already_running' "$T/log.txt")"
kill $P4; wait $P4 2>/dev/null || true

echo "[22] a drive whose files cannot be opened (2026-12-26: stat answered, open() blocked)"
# A named pipe with no writer blocks in open(), as that drive did. AMUX_WT_REAPER_EXTRA_MOUNTS says a
# folder is another volume.
st() { python3 -c 'import json,sys
d=json.load(open(sys.argv[1]))
print(eval(sys.argv[2],{"d":d,"sum":sum,"len":len}))' "$T/state.json" "$1"; }
mkdir -p "$T/cold"; COLD=$(cd "$T/cold" && pwd -P)   # a mount point is never behind a link
export AMUX_REAPER_PROBE_TIMEOUT_S=2 AMUX_WT_REAPER_EXTRA_MOUNTS="$COLD"
new tier1; new tier2; new near
for n in tier1 tier2; do mv "$W/$n" "$T/cold/$n"; ln -s "$T/cold/$n" "$W/$n"; mv "$T/cold/$n/.git" "$T/$n.git"; mkfifo "$T/cold/$n/.git"; done
began=$(date +%s); run --apply; took=$(( $(date +%s) - began ))
check "kept, with a plain reason" keep_unmeasured "$(v tier1)"
check "and the volume named" 1 "$(v tier1 reason | grep -c "its volume $COLD cannot be read now: opening a file there did not finish")"
check "the second one too" "$COLD" "$(v tier2 volume)"
check "the volume is asked once a run" 1 "$(grep -c 'verdict=volume_unresponsive' "$T/log.txt")"
check "the run is not held up (${took}s)" yes "$([ "$took" -lt 60 ] && echo yes || echo "$took")"
check "a checkout on this Mac is still judged and removed" removed "$(v near)"
check "the report names the volume and how many it holds" "$COLD 2" "$(st '" ".join(str(x) for v in d["volumes_unreadable"] for x in (v["volume"], v["worktrees"]))')"
check "the summary says it" 1 "$(grep -c "dead_volumes=$COLD:2 " "$T/log.txt")"
check "the list says it" 1 "$(python3 "$REAPER" list --state "$T/state.json" | grep -c "^$COLD cannot be read now (")"
check "never counted as removable" 0 "$(st 'sum(r["verdict"] in ("would_remove","remove_deferred") and "/tier" in p for p,r in d["entries"].items())')"
for n in tier1 tier2; do rm -f "$T/cold/$n/.git"; cp "$T/$n.git" "$T/cold/$n/.git"; done
run
check "readable again: judged as usual" absent "$(v tier1 volume)"
check "and the report is clear" 0 "$(st 'len(d["volumes_unreadable"])')"
# A healthy volume that holds a link into the dead one is not blamed for it.
mkdir -p "$T/live"; LIVE=$(cd "$T/live" && pwd -P); new here; new through
mv "$W/here" "$LIVE/here"; ln -s "$LIVE/here" "$W/here"
mv "$W/through" "$COLD/through"; ln -s "$COLD/through" "$LIVE/through"; ln -s "$LIVE/through" "$W/through"
mv "$COLD/through/.git" "$T/through.git"; mkfifo "$COLD/through/.git"
AMUX_WT_REAPER_EXTRA_MOUNTS="$COLD:$LIVE" run --only-under "$T/nowhere"
check "through two links, the volume at the end is named" "$COLD" "$(v through volume)"
check "the one in the middle still answers for its own" absent "$(v here volume)"
check "and only one is reported" "$COLD" "$(st '" ".join(x["volume"] for x in d["volumes_unreadable"])')"
rm -f "$COLD/through/.git"; cp "$T/through.git" "$COLD/through/.git"

echo "[23] one checkout on this Mac that blocks"
new hangs; new afterit; mv "$W/hangs/.git" "$T/hangs.git"; mkfifo "$W/hangs/.git"
AMUX_REAPER_STUCK_S=3 run --apply --jobs 1
check "kept as not measured" keep_unmeasured "$(v hangs)"
check "and it says why" 1 "$(v hangs reason | grep -c 'did not finish in 3 s')"
check "the others were still judged, on one thread" removed "$(v afterit)"
check "the report counts it" 1 "$(st 'd["left_out"]["not_answering"]')"
check "the run ended by itself" complete "$(st 'd["last_ended"]')"

echo "[24] a run past its limit ends itself, with its report"
new early
AMUX_REAPER_STUCK_S=600 run --apply --jobs 1 --budget-s 600 --limit-s 12 & P5=$!
for _ in $(seq 40); do kill -0 $P5 2>/dev/null || break; sleep 1; done
check "it ended" no "$(kill -0 $P5 2>/dev/null && echo yes || echo no)"; wait $P5 2>/dev/null || true
check "and says so" 1 "$(grep -c 'verdict=run_limit_reached' "$T/log.txt")"
check "the report is written, and says it was cut" "limit judging" "$(st 'd["last_ended"]+" "+d["last_phase"]')"
check "with what it left out" yes "$(st '"yes" if d["left_out"]["not_judged"]>0 and d["last_considered"]>d["last_judged"] else d["left_out"]')"
check "checkouts it did not reach keep their last answer" yes "$(st '"yes" if len(d["entries"])>=d["last_considered"]-3 else len(d["entries"])')"
rm -f "$W/hangs/.git"; cp "$T/hangs.git" "$W/hangs/.git"
run --apply
check "the next run is not told another is running" 0 "$(grep -c 'verdict=already_running' "$T/log.txt" || true)"

echo "[25] who holds the lock, and a reader that went away"
check "the lock names the run" yes "$(python3 -c 'import json,sys;d=json.load(open(sys.argv[1]));print("yes" if d["pid"]>1 and d["started"]>0 and d["limit_s"]>0 else d)' "$T/state.json.lock")"
rm -f "$T/state.json.new"; before=$(st 'd["last_run"]'); sleep 1
python3 "$REAPER" --repo "$R" --sessions-json "$T/sessions.json" --cwds-json "$T/cwds.json" --settings-json "$T/settings.json" \
  --lands-json "$T/lands.json" --state "$T/state.json" 2>/dev/null | true
for _ in $(seq 60); do [ "$(st 'd["last_run"]')" != "$before" ] && break; sleep 1; done
check "a closed pipe does not end the run before its report" yes "$([ "$(st 'd["last_run"]')" != "$before" ] && echo yes || echo no)"
unset AMUX_REAPER_PROBE_TIMEOUT_S AMUX_WT_REAPER_EXTRA_MOUNTS

echo "[26] the limit as the server meets it: the run leads its own process group"
# The server starts a run with process_group(0) and reads its output through a pipe. An rm that never
# ends stands in for a removal the drive holds up; it has a child of its own.
git clone -q "$T/origin.git" "$T/repo2" 2>/dev/null; R2="$T/repo2"
mkdir -p "$R2/.git/hooks"; cp "$HOOK" "$R2/.git/hooks/post-checkout"
for n in lead1 lead2 lead3; do git -C "$R2" worktree add -q --detach "$W/$n" origin/main >/dev/null 2>&1; age "$W/$n"; done
mkdir -p "$T/bin"
printf '#!/bin/sh\necho $$ >> "%s/rm.pids"\nsleep 600 &\necho $! >> "%s/rm.pids"\nwait\necho late >> "%s/rm.late"\n' "$T" "$T" "$T" > "$T/bin/rm"; chmod +x "$T/bin/rm"
echo '{"mode":"apply","idle_days":3}' > "$T/settings.json"; echo '[]' > "$T/none.json"
lead() { python3 - "$@" <<'PY'
import subprocess, sys, time
limit = float(sys.argv[1]); cmd = sys.argv[2:]
p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True, text=True)
try:
    out, _ = p.communicate(timeout=limit)
    print(out); print("LEADER ended", p.returncode)
except subprocess.TimeoutExpired:
    print("LEADER still running")
    import os, signal
    os.killpg(p.pid, signal.SIGKILL)
PY
}
RUN2=(python3 "$REAPER" --apply --repo "$R2" --sessions-json "$T/none.json" --cwds-json "$T/none.json" --settings-json "$T/settings.json" --lands-json "$T/lands.json" --state "$T/state2.json" --grace-h 1)
st2() { python3 -c 'import json,sys
d=json.load(open(sys.argv[1])); print(eval(sys.argv[2],{"d":d,"sum":sum,"len":len}))' "$T/state2.json" "$1"; }
gone() { local p; for p in $(cat "$T/rm.pids"); do kill -0 "$p" 2>/dev/null && { echo "$p alive"; return; }; done; echo gone; }
PATH="$T/bin:$PATH" lead 150 "${RUN2[@]}" --limit-s 40 > "$T/lead.txt"
check "it ended by itself, at its limit" 1 "$(grep -c 'LEADER ended' "$T/lead.txt")"
check "with no error of its own" 0 "$(grep -c 'Traceback\|Error' "$T/lead.txt" || true)"
check "a removal was under way" 2 "$(wc -l < "$T/rm.pids" | tr -d ' ')"
check "the child and what the child started are gone" gone "$(gone)"
check "the report is written, and says where it was cut" "limit removing" "$(st2 'd["last_ended"]+" "+d["last_phase"]')"
check "it never says the cut one was removed" 0 "$(st2 'd["last_counts"].get("removed",0)')"
held=$(ls "$T/amux/worktree-trash" | grep -c '^lead.*[0-9]$' || true); left=$(ls -d "$W"/lead* | wc -l | tr -d ' ')
sleep 4
check "nothing is removed after the limit" "1 2" "$held $left"
check "and still nothing a little later" "$held $left" "$(ls "$T/amux/worktree-trash" | grep -c '^lead.*[0-9]$' || true) $(ls -d "$W"/lead* | wc -l | tr -d ' ')"
check "the removal it cut did not go on either" no "$([ -e "$T/rm.late" ] && echo yes || echo no)"
lead 150 "${RUN2[@]}" > "$T/lead.txt"
check "the lock went with it: the next run finishes all three" 1 "$(grep -c 'verdict=interrupted_finished' "$T/lead.txt")"
check "none is left" "0 0" "$(ls "$T/amux/worktree-trash" | grep -c lead || true) $(ls -d "$W"/lead* 2>/dev/null | wc -l | tr -d ' ')"

echo "[27] the lock while a run past its limit cannot be ended"
python3 -c 'import fcntl,json,os,sys,time
f=open(sys.argv[1],"a+"); fcntl.flock(f,fcntl.LOCK_EX); f.truncate(0); f.write(json.dumps({"pid":os.getpid(),"started":time.time()-9000,"limit_s":10})); f.flush(); time.sleep(300)' "$T/state2.json.lock" & P6=$!
sleep 1; git -C "$R2" worktree add -q --detach "$W/lead4" origin/main >/dev/null 2>&1; age "$W/lead4"
lead 60 "${RUN2[@]}" > "$T/lead.txt"
check "the next one starts nothing beside it, and says how long it has run" 1 "$(grep -c "already_running .*pid=$P6 running_s=90" "$T/lead.txt")"
check "and removes nothing" yes "$([ -d "$W/lead4" ] && echo yes || echo no)"
kill $P6; wait $P6 2>/dev/null || true

echo
echo "[28] a worktree on a volume that does not answer"
# The cold tier moves an old worktree to another volume and leaves a symlink.
# Its .git is a FIFO here, so any open() of it blocks for ever, as reads did on
# the hung USB drive on 2026-12-26.
new cold; mkdir -p "$T/bulk"; B=$(cd "$T/bulk" && pwd -P)   # a mount point is a real path
mv "$W/cold" "$B/cold"; ln -s "$B/cold" "$W/cold"
rm "$T/bulk/cold/.git"; mkfifo "$T/bulk/cold/.git"
( export AMUX_WT_REAPER_EXTRA_MOUNTS="$B"; run ) & P=$!   # the probe opens that .git itself
for _ in $(seq 120); do kill -0 $P 2>/dev/null || break; sleep 1; done
hung=no; if kill -0 $P 2>/dev/null; then hung=yes; pkill -f "$REAPER" 2>/dev/null; kill $P 2>/dev/null; fi; wait $P 2>/dev/null || true
check "the run finishes (no thread waits on the dead volume)" no "$hung"
check "its worktree is kept, with the reason" keep_unmeasured "$(v cold)"
check "the run names the volume" 1 "$(grep -c "verdict=volume_unresponsive mount=$B" "$T/log.txt")"
check "and the summary carries it" 1 "$(grep -c "dead_volumes=$B" "$T/log.txt")"
rm -f "$T/bulk/cold/.git"; rm -f "$W/cold"; rm -rf "$T/bulk"

echo "[29] only folders amux manages, by where it is and where it leads"
out() { git -C "$R" worktree add -q --detach "$1" origin/main >/dev/null 2>&1; age "$1"; }
mkdir -p "$T/Documents/Codex" "$T/tier/other" "$R/.worktrees" "$R/.claude/worktrees" "$T/amux/tmp/lane"
out "$T/Documents/Codex/theirs"; out "$R/.worktrees/iso"; out "$R/.claude/worktrees/agent"; out "$T/amux/tmp/lane/adhoc"
out "$T/Documents/Codex/half"; echo mine > "$T/Documents/Codex/half/f"
out "$T/amux/workother"                                                     # a name that only starts like one
echo f > "$T/tier/other/f"
out "$T/amux/tmp/lane/inlink"; mv "$T/amux/tmp/lane/inlink" "$T/tier/inlink"; ln -s "$T/tier/inlink" "$T/amux/tmp/lane/inlink"
out "$T/amux/tmp/lane/outlink"; mv "$T/amux/tmp/lane/outlink" "$T/Documents/outlink"; ln -s "$T/Documents/outlink" "$T/amux/tmp/lane/outlink"
out "$T/Documents/fromout"; mv "$T/Documents/fromout" "$T/amux/tmp/lane/target"; ln -s "$T/amux/tmp/lane/target" "$T/Documents/fromout"
AMUX_REAPER_COLD_TIER="$T/tier" run
for n in iso agent adhoc; do check "$n: a folder amux makes" would_remove "$(v $n)"; done
check "a link in a managed folder into the cold tier" would_remove "$(v inlink)"
for n in theirs workother outlink fromout; do check "$n: kept" keep_outside "$(v $n)"; done
check "listed with why, and that it could go by hand" 1 "$(v theirs reason | grep -c '^outside the folders amux manages; otherwise: ')"
check "whatever its state" keep_outside "$(v half)"
check "and what that state is" yes "$(v half otherwise | grep -qE 'dirty|untracked' && echo yes || v half otherwise)"
check "the same link, with the tier somewhere else" keep_outside "$(run; v inlink)"
AMUX_REAPER_COLD_TIER="$T/tier" run --apply
for n in "$T/Documents/Codex/theirs" "$T/Documents/Codex/half" "$T/amux/workother" "$T/Documents/outlink" "$T/amux/tmp/lane/target"; do check "still there: ${n##*/}" yes "$([ -d "$n" ] && echo yes || echo no)"; done
check "a moved one went, with its link, and nothing beside it" "no no yes" "$([ -e "$T/tier/inlink" ] && echo yes || echo no) $([ -L "$T/amux/tmp/lane/inlink" ] && echo yes || echo no) $([ -f "$T/tier/other/f" ] && echo yes || echo no)"
check "and git's record of it" 0 "$(git -C "$R" worktree list | grep -c inlink)"
check "the managed ones went" "no no" "$([ -d "$R/.worktrees/iso" ] && echo yes || echo no) $([ -d "$T/amux/tmp/lane/adhoc" ] && echo yes || echo no)"

echo "[30] nothing is removed from a repository that was not judged to the end"
R3="$T/repo3"; git clone -q "$T/origin.git" "$R3" 2>/dev/null; mkdir -p "$R3/.git/hooks"; cp "$HOOK" "$R3/.git/hooks/post-checkout"
for n in part1 part2; do git -C "$R3" worktree add -q --detach "$W/$n" origin/main >/dev/null 2>&1; age "$W/$n"; done
git -C "$R3" worktree add -q --detach "$W/gone3" origin/main >/dev/null 2>&1; rm -rf "${W:?}/gone3"
RUN3=(python3 "$REAPER" --apply --repo "$R3" --sessions-json "$T/none.json" --cwds-json "$T/none.json" --settings-json "$T/settings.json" --lands-json "$T/lands.json" --state "$T/state3.json" --json "$T/out.json" --grace-h 1)
"${RUN3[@]}" --budget-s 0 > "$T/log.txt" 2>&1 || true
check "nothing judged: it says how many are left" 1 "$(grep -c "verdict=repo_unfinished repo=.*repo3 not_judged=4" "$T/log.txt")"
check "nothing went" "yes yes" "$([ -d "$W/part1" ] && echo yes || echo no) $([ -d "$W/part2" ] && echo yes || echo no)"
# One that hangs holds the only thread, so the run ends with some of the four not reached.
mv "$W/part1/.git" "$T/part1.git"; mkfifo "$W/part1/.git"
AMUX_REAPER_STUCK_S=4 "${RUN3[@]}" --jobs 1 --budget-s 3 > "$T/log.txt" 2>&1 || true
rm -f "$W/part1/.git"; cp "$T/part1.git" "$W/part1/.git"; age "$W/part1"
if grep -q 'verdict=repo_unfinished' "$T/log.txt"; then check "some judged, some not: still nothing went" yes "$([ -d "$W/part2" ] && echo yes || echo no)"; else ok "the short run reached them all on this machine"; fi
check "and git's record of the missing one stays while it is unfinished" 1 "$([ -d "$W/part2" ] && git -C "$R3" worktree list | grep -c gone3 || echo 1)"
"${RUN3[@]}" > "$T/log.txt" 2>&1 || true
check "judged to the end: they go" "no no" "$([ -d "$W/part1" ] && echo yes || echo no) $([ -d "$W/part2" ] && echo yes || echo no)"
check "and the report has nothing unfinished" 0 "$(python3 -c 'import json,sys;print(len(json.load(open(sys.argv[1]))["repos_unfinished"]))' "$T/state3.json")"

echo "a repo whose shared branch is staging, landed by squash-merged pull requests"
R4="$T/repo4"
git init -q --bare -b staging "$T/origin4.git"; git clone -q "$T/origin4.git" "$R4" 2>/dev/null
echo a > "$R4/f"; g "$R4" add f; g "$R4" commit -m base; g "$R4" push -q origin HEAD:staging; g "$R4" fetch -q origin; git -C "$R4" remote set-head origin staging
git -C "$R4" config --unset-all amux.base 2>/dev/null || true
four() { git -C "$R4" worktree add -q --detach "$W/$1" origin/staging >/dev/null 2>&1; }
work() { for n in 1 2; do echo "$1$n" > "$W/$1/$1$n"; g "$W/$1" add "$1$n"; g "$W/$1" commit -m "$1 part $n"; done; }
squash() { g "$R4" merge -q --squash "$(git -C "$W/$1" rev-parse HEAD)"; g "$R4" commit -m "$1 (#1)"; }
four sq; work sq; four sqopen; work sqopen; four sqback; work sqback; four sqmerge; work sqmerge
squash sq; squash sqback; g "$R4" revert --no-edit HEAD
echo later > "$R4/later"; g "$R4" add later; g "$R4" commit -m later; g "$R4" push -q origin HEAD:staging; g "$R4" fetch -q origin
# Taking the shared branch in again before the merge, as a pull request often does.
g "$W/sqmerge" merge -q --no-edit origin/staging; squash sqmerge; g "$R4" push -q origin HEAD:staging; g "$R4" fetch -q origin
for w in sq sqopen sqback sqmerge; do age "$W/$w"; done
echo '{"mode":"dry_run","idle_days":0.04}' > "$T/settings4.json"   # no owner is known here, so only the idle limit lets one go
python3 "$REAPER" --repo "$R4" --sessions-json "$T/none.json" --cwds-json "$T/none.json" --settings-json "$T/settings4.json" --lands-json "$T/lands.json" --state "$T/state4.json" --json "$T/out.json" --grace-h 1 > "$T/log.txt" 2>&1 || true
check "the base is named" 1 "$(grep -c 'verdict=repo_base .*base=origin/staging' "$T/log.txt")"
check "squash-merged -> would_remove" "would_remove squashed" "$(v sq) $(v sq landed)"
check "and after taking the base in" "would_remove squashed" "$(v sqmerge) $(v sqmerge landed)"
check "an open pull request's work is never landed" unlanded "$(v sqopen landed)"
check "squashed, then reverted: still unlanded" unlanded "$(v sqback landed)"
mkdir -p "$R4/.amux"; printf '[repo]\n\tbase = nosuch\n' > "$R4/.amux/repo.conf"
check "a base that is not there is passed over" refs/remotes/origin/staging "$(cd "$HERE" && python3 -c 'import importlib.util,sys;s=importlib.util.spec_from_file_location("r",sys.argv[1]);m=importlib.util.module_from_spec(s);sys.modules["r"]=m;s.loader.exec_module(m);print(m.base_ref(sys.argv[2]))' "$REAPER" "$R4")"

if [ "$fails" = 0 ]; then echo "worktree-reaper suite: PASS"; else echo "worktree-reaper suite: FAIL ($fails)"; exit 1; fi
