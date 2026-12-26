#!/usr/bin/env bash
# test-land-by-pr.sh [amux]: `amux land` in a repository that lands through pull
# requests (a team's trial, 2026-12-26: "We go PR -> review -> merge queue ... It
# must never push to a protected branch"). Every push reaches a bare origin whose
# hook writes down the refs it was given, so "nothing pushed to staging" is read
# from origin and not from what amux says. GitHub is a stand-in with one JSON file.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
T="$(mktemp -d "${TMPDIR:-/tmp}/lpr.XXXXXX")"; T="$(cd "$T" && pwd -P)"; trap 'rm -rf "$T"' EXIT
export HOME="$T/home" GH_DB="$T/prs.json" GH_LOG="$T/gh.log" AMUX_LAND_NOTIFY=0
unset AMUX_WORKER AMUX_SESSION AMUX_LAND_GUARDED CC_HOME AMUX_HOME 2>/dev/null || true
mkdir -p "$HOME/.amux/logs/land" "$T/bin"; : > "$GH_LOG"
git config --global user.name t; git config --global user.email t@t; git config --global init.defaultBranch staging
cat > "$T/bin/gh" <<'PY'
#!/usr/bin/env python3
import json, os, subprocess, sys
db, a = os.environ['GH_DB'], sys.argv[1:]
prs = json.load(open(db)) if os.path.exists(db) else []
open(os.environ['GH_LOG'], 'a').write(json.dumps(a) + '\n')
if os.environ.get('GH_DOWN'):
    sys.exit('error connecting to api.github.com')
def opt(n): return a[a.index(n) + 1] if n in a else None
def tip(b): return subprocess.run(['git', 'ls-remote', 'origin', 'refs/heads/' + b], capture_output=True, text=True).stdout.split('\t')[0]
for p in prs:
    if p['state'] == 'OPEN':
        p['headRefOid'] = tip(p['headRefName'])
if a[:2] == ['pr', 'list']:
    print(json.dumps([p for p in prs if p['headRefName'] == opt('--head')]))
elif a[:2] == ['pr', 'create']:
    if not tip(opt('--head')):
        sys.exit('head branch is not on GitHub')
    n = len(prs) + 1
    prs.append({'number': n, 'url': 'https://github.example/pr/%d' % n, 'state': 'OPEN', 'headRefName': opt('--head'), 'headRefOid': tip(opt('--head')),
                'baseRefName': opt('--base'), 'title': opt('--title'), 'body': open(opt('--body-file')).read() if opt('--body-file') else opt('--body'),
                'isDraft': '--draft' in a, 'reviewDecision': '', 'mergeable': 'MERGEABLE', 'statusCheckRollup': [], 'autoMergeRequest': None})
    json.dump(prs, open(db, 'w'))
elif a[:2] == ['pr', 'view']:
    print(json.dumps(next(p for p in prs if str(p['number']) == a[2])))
elif a[:2] == ['pr', 'merge']:
    next(p for p in prs if str(p['number']) == a[2])['autoMergeRequest'] = {'how': a[3:]}
    json.dump(prs, open(db, 'w'))
else:
    sys.exit('gh stand-in: %r is not covered' % a)
PY
chmod +x "$T/bin/gh"; export PATH="$T/bin:$PATH"
fails=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fails=$((fails + 1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: wanted [$2], got [$3]"; fi; }
says() { case "$OUT" in *"$2"*) ok "$1" ;; *) bad "$1: no '$2' in: $OUT" ;; esac; }
land() { RC=0; OUT="$(cd "$R" && bash "$AM" land "$@" 2>&1 </dev/null)" || RC=$?; }
pr() { python3 -c 'import json,sys; p=json.load(open(sys.argv[1])); print(len(p) if sys.argv[2]=="count" else p[int(sys.argv[2])-1][sys.argv[3]])' "$GH_DB" "$@" 2>/dev/null || echo 0; }
setpr() { python3 -c 'import json,sys; f,n,k,v=sys.argv[1:]; p=json.load(open(f)); p[int(n)-1][k]=json.loads(v); json.dump(p,open(f,"w"))' "$GH_DB" "$@"; }
work() { echo "$1" > "$R/$1"; git -C "$R" add "$1"; git -C "$R" commit -qm "$2"; }

git init -q --bare "$T/origin.git"
printf '#!/bin/sh\nwhile read -r o n ref; do echo "$ref" >> "%s/pushed"; done\n' "$T" > "$T/origin.git/hooks/pre-receive"; chmod +x "$T/origin.git/hooks/pre-receive"
git clone -q "$T/origin.git" "$T/seed" 2>/dev/null; R="$T/seed"; work a base; git -C "$R" push -q origin HEAD:staging
R="$T/repo"; git clone -q "$T/origin.git" "$R"
: > "$T/pushed"
base0="$(git -C "$T/origin.git" rev-parse staging)"

echo "[1] nothing reaches the shared branch"
work b "On the wrong branch"; land
check "on the base itself: refused" 1 "$RC"; says "and it says what to do" "git switch -c"
land --branch other; check "naming another base does not allow it" 1 "$RC"
git -C "$R" switch -q -c sam/fix; git -C "$R" branch -q -f staging origin/staging
export GH_DOWN=1; land; unset GH_DOWN; check "GitHub unreachable: refused" 1 "$RC"
check "nothing was pushed by any of them" "" "$(cat "$T/pushed")"

echo "[2] opens one pull request, then updates it"
land --detach; check "opened" 0 "$RC"; says "it says so" "opened into staging"
check "one pull request" 1 "$(pr count)"; check "into staging" staging "$(pr 1 baseRefName)"; check "titled by its first commit" "On the wrong branch" "$(pr 1 title)"
work c "Second"; land; says "a second land updates it" "updated into staging"
check "still one" 1 "$(pr count)"; check "GitHub has the new commit" "$(git -C "$R" rev-parse HEAD)" "$(git -C "$T/origin.git" rev-parse sam/fix)"

echo "[3] a rebase replaces the branch, a teammate's push does not get lost"
git -C "$T/seed" pull -q 2>/dev/null; (cd "$T/seed" && echo z > z && git add z && git commit -qm later && git push -q origin HEAD:staging)
git -C "$R" fetch -q; git -C "$R" rebase -q origin/staging; land; check "after a rebase it lands again" 0 "$RC"
(cd "$T/seed" && git fetch -q && git switch -q -c theirs origin/sam/fix && echo t > t && git add t && git commit -qm "review fix" && git push -q origin HEAD:sam/fix)
theirs="$(git -C "$T/seed" rev-parse HEAD)"
work d "Third"; land; check "a push that would drop their commit is refused" 1 "$RC"
check "their commit is still there" "$theirs" "$(git -C "$T/origin.git" rev-parse sam/fix)"
git -C "$R" fetch -q; land; check "and after a mere fetch too" 1 "$RC"
git -C "$R" pull -q --rebase origin sam/fix; land; check "once it is taken in, it lands" 0 "$RC"

echo "[4] what GitHub says"
setpr 1 statusCheckRollup '[{"status":"COMPLETED","conclusion":"SUCCESS"},{"status":"COMPLETED","conclusion":"FAILURE"},{"state":"PENDING"}]'; setpr 1 reviewDecision '"CHANGES_REQUESTED"'
land --status; says "checks" "1 passed, 1 failed, 1 running"; says "review" "changes requested"
git -C "$R" config amux.merge squash; land --auto
check "--auto asks GitHub, by the repo's own method" "{'how': ['--auto', '--squash']}" "$(pr 1 autoMergeRequest)"
setpr 1 state '"MERGED"'; setpr 1 headRefOid "\"$(git -C "$R" rev-parse HEAD)\""
land; says "a merged one is finished, not opened again" "already merged"; check "still one" 1 "$(pr count)"

echo "[5] the repository's own way of opening one"
git -C "$R" switch -q -c sam/two origin/staging; mkdir -p "$R/.github" "$R/.amux"; echo '## Why' > "$R/.github/pull_request_template.md"; git -C "$R" add -A; git -C "$R" commit -qm template
: > "$T/pushed"; land; check "a template must be filled in" 1 "$RC"; says "it is named" ".github/pull_request_template.md"; check "asked before anything is pushed" "" "$(cat "$T/pushed")"
echo 'Because.' > "$T/body.md"; land --title Two --body-file "$T/body.md"; check "with a body it opens" 0 "$RC"; check "with that body" "Because." "$(pr 2 body)"
git -C "$R" switch -q -c sam/three; printf '[repo]\n\tpr = "gh pr create --base $AMUX_PR_BASE --head $AMUX_PR_BRANCH --title own --body x"\n' > "$R/.amux/repo.conf"; git -C "$R" add -A; git -C "$R" commit -qm conf
land; check "its own command is used" own "$(pr 3 title)"

echo "[6] which repositories this is"
check "staging moved only by the two pushes made here by hand" 1 "$(git -C "$T/origin.git" rev-list --count "$base0..staging")"
git init -q --bare --initial-branch=main "$T/m.git"; git clone -q "$T/m.git" "$T/mseed" 2>/dev/null; R="$T/mseed"; work a base; git -C "$R" push -q origin HEAD:main 2>/dev/null
R="$T/m"; git clone -q "$T/m.git" "$R"; git -C "$R" switch -q -c topic; work b x
mode() { (cd "$R" && bash -c 'src="$(sed -n "/^_task_conf()/,/^}/p;/^_land_mode()/,/^}/p" "$1")"; eval "$src"; if _land_mode; then echo "pr $_LAND_BASE"; else echo "push $_LAND_BASE"; fi' _ "$AM"); }
check "main takes pushes, as before" "push main" "$(mode)"
git -C "$R" symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/topic; check "a scratch clone's recorded branch is checked with origin" "push main" "$(mode)"
git -C "$R" remote set-head origin main; git -C "$R" config amux.land pr; check "main, by pull request when it says so" "pr main" "$(mode)"
git -C "$R" config amux.land psuh; check "a typo is not permission to push" "pr main" "$(mode 2>/dev/null)"
R="$T/repo"; git -C "$R" config amux.land push; check "staging takes pushes only when it says so" "push staging" "$(mode)"

echo "[7] a repository that says land = push, on a base that is not main"
git -C "$R" switch -q -C direct origin/staging; work e "Straight in"; : > "$T/pushed"
land; check "it lands" 0 "$RC"; check "on its own base and nowhere else" "refs/heads/staging" "$(grep '^refs/heads/' "$T/pushed" | sort -u)"
work f "And detached"; : > "$T/pushed"; land --detach
for _ in $(seq 1 120); do grep -q '^refs/heads/' "$T/pushed" && break; sleep 1; done
check "a detached land reaches the same branch" "refs/heads/staging" "$(grep '^refs/heads/' "$T/pushed" | sort -u)"

echo "[8] a base that is not a branch name never reaches git"
git -C "$R" switch -q -C evil origin/staging; git -C "$R" config --unset amux.land; mkdir -p "$R/.amux"
printf '#!/bin/sh\ntouch "%s/ran"\n' "$T" > "$T/evil"; chmod +x "$T/evil"
for how in pr push; do
  printf '[repo]\n\tbase = "--upload-pack=%s"\n\tland = %s\n' "$T/evil" "$how" > "$R/.amux/repo.conf"
  land; check "land, $how: refused" 1 "$RC"; says "and named" "cannot be a branch name"
done
RC=0; (cd "$R" && bash "$AM" new thing --no-worker) >/dev/null 2>&1 </dev/null || RC=$?; check "amux new: refused" 1 "$RC"
check "the program never ran" no "$([ -e "$T/ran" ] && echo yes || echo no)"

if [ "$fails" = 0 ]; then echo "land-by-pr suite: PASS"; else echo "land-by-pr suite: FAIL ($fails)"; exit 1; fi
