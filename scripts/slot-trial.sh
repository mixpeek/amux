#!/usr/bin/env bash
# Scratch only: never lands.
export GIT_CONFIG_GLOBAL="$HOME/.gitconfig"
git config --global user.name t; git config --global user.email t@t; git config --global init.defaultBranch main
O="$(mktemp -d)"
bad=0
if [ "$1" = audit ]; then
  git clone -q "https://github.com/$GITHUB_REPOSITORY" "$O/repo" || exit 1
  git -C "$O/repo" log -1 --format='MAIN %H'
  python3 scripts/slot-audit.py "$O/repo" scripts/audit.list "$RUNNER_TEMP/audit.json"; exit $?
fi
if [ "$1" = suites ]; then
  for t in precheck-slot-release precheck-timeouts; do
    s=$(date +%s); bash "scripts/test-land-$t.sh" > "$O/$t" 2>&1; rc=$?
    echo "SUITE $t rc=$rc $(( $(date +%s) - s ))s"; [ $rc = 0 ] || { bad=1; grep -aE '^ *FAIL' "$O/$t"; }
  done
  s=$(date +%s); python3 scripts/test-land-gate-sparse.py > "$O/sp" 2>&1; echo "SUITE gate-sparse rc=$? $(( $(date +%s) - s ))s"; grep -a FAIL "$O/sp"
  pip -q install pytest > /dev/null 2>&1
  python3 scripts/git-hooks/test_land_gate.py > "$O/lg" 2>&1; echo "SUITE test_land_gate rc=$?"; grep -aiE 'fail|error' "$O/lg" | tail -8; tail -2 "$O/lg"
  for t in own-tree rust-select revert-first one-build host-and-assets checks-leg push-hooks-leg; do
    python3 "scripts/test-land-gate-$t.py" > "$O/$t" 2>&1; echo "SUITE gate-$t rc=$?"
  done
fi
m() { # <test> <name> <old> <new>: the test must go red
  cp amux "$O/amux"
  O1="$3" N1="$4" python3 -c 'import os; s=open("amux").read(); o=os.environ["O1"]; assert s.count(o)==1,(o,s.count(o)); open("amux","w").write(s.replace(o,os.environ["N1"]))' || { echo "BREAK $2 not applied"; cp "$O/amux" amux; bad=1; return; }
  bash "scripts/test-land-precheck-$1.sh" > "$O/$2" 2>&1; rc=$?
  echo "BREAK $2 rc=$rc"; grep -aE '^ *FAIL' "$O/$2"; [ $rc != 0 ] || bad=1
  cp "$O/amux" amux
}
m slot-release no-unlink 'unlink $slot if defined $l && $l eq $own;' ''
m slot-release bound-reads-red 'exit($freed ? 145 : 142)' 'exit 1'
m slot-release variable-kept 'delete $ENV{AMUX_LAND_PC_SLOT_RELEASE} if $slot eq "";' ''
m slot-release folder-kept 'rm -rf -- "${_LAND_PC_REL:?}"' 'true'
m slot-release short-bound '$freed = 1; alarm $more;' '$freed = 1; alarm 2;'
m timeouts late-goes-first '_late=1; _pfx="wait-9-"; fi' '_late=1; fi'
m timeouts never-final '[ "$_late" = 1 ] && [ "$_to" -ge 2 ]' '[ "$_late" = 1 ] && [ "$_to" -ge 99 ]'
m timeouts no-give-up '[ "$_late" = 1 ] && [ "$(date +%s)" -ge "$_dl" ]' 'false'
exit $bad
